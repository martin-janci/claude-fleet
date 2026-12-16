//! Typed registry of the operator-facing settings stored in the `settings`
//! table (key → string). Every key the Settings dialog can edit is declared
//! here with its default and value shape, so the Tauri command that writes a
//! setting can refuse unknown keys and garbage values, and every backend
//! reader (reconcile tick, playbooks, GC, project discovery) resolves the
//! same default.
//!
//! Keys that other subsystems own and write themselves — the hub daemon's
//! `hub.*` and the control API's `mcp.*` — are registered READ-ONLY
//! (decision D-P7): they carry metadata and a place on a page, `describe`
//! shows their stored value, and [`set`] refuses them, naming where they are
//! changed ([`Spec::owned_by`]). Their owners keep reading them their own
//! way; nothing here changes what a value means to them.
//!
//! Never registered, so never described or shown: secrets and key material
//! (`mcp.token`, `hub.tls_key`, `hub.tls_cert`, `operator.token_sha`,
//! `hub.client_plaintext_token`), internal state that is not a setting
//! (`operator.session`, `operator.host`, `operator.login`, `fleet.id`), and `ui.quick_replies`,
//! a list with its own tool (`never_registered_keys_stay_out`).

use crate::ipc_error::{codes, IpcError};
use crate::store::Store;
use std::collections::BTreeMap;

/// Value shape a setting accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `"true"` / `"false"`.
    Bool,
    /// A comma-separated subset of a fixed set of strings (`""` = none),
    /// stored in the set's order without duplicates.
    ChoiceSet(&'static [&'static str]),
    /// Integer seconds in `0..=MAX_SECS` (`0` usually means "disabled" /
    /// "never").
    Secs,
    /// Integer seconds in `min..=MAX_SECS`: a cadence with no "disabled"
    /// value (an opt-in toggle elsewhere turns the feature off).
    SecsMin(u64),
    /// Integer in `min..=max` (a count or size, not seconds).
    Int { min: u64, max: u64 },
    /// One of a fixed set of strings.
    Choice(&'static [&'static str]),
    /// JSON object `{ "<host alias>": "<projects root>" }`. Every alias must
    /// pass `validate::host_alias`, every path `validate_base_path`. `{}`
    /// means "no per-host overrides".
    PathMap,
    /// JSON array of positive integer ids (`[3, 7]`), stored sorted and
    /// without duplicates. `[]` means "none".
    IdSet,
    /// JSON object `{ "<model fragment>": {input, output, cache_write,
    /// cache_read} }` in USD per million tokens (`service::usage`). `{}`
    /// means "built-in prices only".
    PriceMap,
    /// One line of text, at most `max` bytes, no control characters.
    Text { max: usize },
    /// A daily time range `HH:MM-HH:MM` (24-hour, local to whoever reads
    /// it; it may run past midnight), or `""` for none.
    TimeRange,
}

/// Upper bound for `Kind::Secs` (ten years): keeps every `secs as i64`
/// arithmetic in the sweeper far from overflow.
pub const MAX_SECS: u64 = 10 * 365 * 24 * 3600;

/// Upper bound on one projects-root path.
pub const MAX_PATH_LEN: usize = 1024;

/// One registered setting: its value shape (what the write gate checks) and
/// everything a UI, the docs and an agent need to present it (`describe`).
/// The metadata is the ONE copy: the settings pages, the generated doc
/// tables (`settings_doc_gen`) and `get_settings { describe: true }` all read
/// it here. Build one with [`Spec::new`] and the `const` modifiers below.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub key: &'static str,
    pub default: &'static str,
    pub kind: Kind,
    /// Short sentence-case name, e.g. "Reconcile interval".
    pub label: &'static str,
    /// One or two plain sentences on what the setting does, for the page,
    /// the docs and an agent. Plain text: no markup, no internal task ids.
    pub help: &'static str,
    /// The unit the value is shown in. A `Secs` / `SecsMin` value is always
    /// STORED in seconds; `Hours` / `Minutes` / `Days` here only ask the UI
    /// to convert it.
    pub unit: Unit,
    /// What `0` means ("off", "never", "forever"), when it means something
    /// other than the number. `None` for a kind that cannot be 0 or where 0
    /// is just a count.
    pub zero: Option<&'static str>,
    pub tags: &'static [Tag],
    pub danger: Danger,
    pub restart: Restart,
    pub ai: AiPolicy,
    /// `Some(how)`: another subsystem owns and writes this key, and `how`
    /// says where a person changes it. [`set`] refuses it.
    pub owned_by: Option<&'static str>,
    /// Display labels for a `Choice` / `ChoiceSet`'s options, `(value,
    /// label)`, covering every option when set; empty shows the raw values.
    pub option_labels: &'static [(&'static str, &'static str)],
    /// An org may set its own value (org administration phase C): a session
    /// of that org reads it instead of the fleet's ([`get_string_for`]).
    pub per_org: bool,
}

/// The unit a setting's value is shown in (see [`Spec::unit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    None,
    Ms,
    Seconds,
    Minutes,
    Hours,
    Days,
    Percent,
    Kib,
    Mib,
    Tokens,
    Count,
    /// Whole US dollars.
    Usd,
}

impl Unit {
    /// The unit as a word for docs and range text ("" for `None`).
    pub fn word(self) -> &'static str {
        match self {
            Unit::None => "",
            Unit::Ms => "ms",
            Unit::Seconds => "seconds",
            Unit::Minutes => "minutes",
            Unit::Hours => "hours",
            Unit::Days => "days",
            Unit::Percent => "%",
            Unit::Kib => "KiB",
            Unit::Mib => "MiB",
            Unit::Tokens => "tokens",
            Unit::Count => "",
            Unit::Usd => "USD",
        }
    }
}

/// Where a setting belongs in a UI and what it implies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tag {
    /// Rarely changed: a page folds it into its "Advanced" section.
    Advanced,
    /// A feature that is off by default and still being evaluated.
    Experimental,
    /// Turning it on can send data off this machine.
    Network,
    /// Spends model calls or tokens.
    Ai,
}

/// How much a change needs confirming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "level", content = "message")]
pub enum Danger {
    None,
    /// Confirm with this sentence, which names the consequence.
    Confirm(&'static str),
}

/// When a changed value takes effect, if not on the next read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Restart {
    None,
    /// Read once at launch: applies after the app or hub restarts.
    App,
    /// Applies when the Claude Code hooks are next installed on a host.
    Hooks,
}

/// Where a setting's value lives, as a settings row's scope pill says it
/// (Orbit Fleet G1.5). Derived from the spec ([`Spec::scope`]), never set on
/// its own, so it cannot disagree with [`Spec::per_org`] or
/// [`Spec::owned_by`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// One value for the whole fleet, kept where the fleet lives: on the hub
    /// when this app is paired with one, else in this app.
    Fleet,
    /// A fleet value that an org may override with its own.
    Org,
    /// The running process's own value (the hub daemon's serve flags, the
    /// control API): each app or hub keeps its own, nothing shares it.
    Process,
}

impl Scope {
    /// The scope in words, for the generated docs.
    pub fn word(self) -> &'static str {
        match self {
            Scope::Fleet => "fleet",
            Scope::Org => "fleet, per org",
            Scope::Process => "per process",
        }
    }
}

/// What an agent may do with a setting (design D-P4): propose a value for a
/// person to accept, fill it inside a flow a person started, or nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AiPolicy {
    Suggest,
    Fill,
    Never,
}

impl Spec {
    /// Where the value lives (see [`Scope`]).
    pub const fn scope(&self) -> Scope {
        if self.owned_by.is_some() {
            Scope::Process
        } else if self.per_org {
            Scope::Org
        } else {
            Scope::Fleet
        }
    }

    /// A setting with no unit, tags, danger or restart, that an agent may
    /// only suggest.
    pub const fn new(
        key: &'static str,
        default: &'static str,
        kind: Kind,
        label: &'static str,
        help: &'static str,
    ) -> Self {
        Spec {
            key,
            default,
            kind,
            label,
            help,
            unit: Unit::None,
            zero: None,
            tags: &[],
            danger: Danger::None,
            restart: Restart::None,
            ai: AiPolicy::Suggest,
            owned_by: None,
            option_labels: &[],
            per_org: false,
        }
    }
    /// An org may set its own value of it.
    pub const fn per_org(self) -> Self {
        Spec {
            per_org: true,
            ..self
        }
    }
    pub const fn unit(self, unit: Unit) -> Self {
        Spec { unit, ..self }
    }
    pub const fn zero(self, meaning: &'static str) -> Self {
        Spec {
            zero: Some(meaning),
            ..self
        }
    }
    pub const fn tags(self, tags: &'static [Tag]) -> Self {
        Spec { tags, ..self }
    }
    /// A change needs confirming with `message`; an agent may never make it.
    pub const fn danger(self, message: &'static str) -> Self {
        Spec {
            danger: Danger::Confirm(message),
            ai: AiPolicy::Never,
            ..self
        }
    }
    pub const fn restart(self, restart: Restart) -> Self {
        Spec { restart, ..self }
    }
    pub const fn ai(self, ai: AiPolicy) -> Self {
        Spec { ai, ..self }
    }
    pub const fn labels(self, option_labels: &'static [(&'static str, &'static str)]) -> Self {
        Spec {
            option_labels,
            ..self
        }
    }
    /// Read-only here: `how` names where the key is changed. An agent never
    /// writes it either.
    pub const fn owned_by(self, how: &'static str) -> Self {
        Spec {
            owned_by: Some(how),
            ai: AiPolicy::Never,
            ..self
        }
    }
}

// ── keys ──
pub const RECONCILE_INTERVAL_SECS: &str = "reconcile.interval_secs";
/// A `working` row with no hook, no turn, no transcript growth and no pane
/// output for this long is demoted to `idle` by the tick (lifecycle F2).
/// `0` turns the rule off.
pub const RECONCILE_STALE_WORKING_SECS: &str = "reconcile.stale_working_secs";
/// How long a `stale_working` stamp asks for a look before the tick lifts
/// it on its own. An attach or any hook lifts it sooner. `0` = never by age.
pub const RECONCILE_STALE_WORKING_TTL_SECS: &str = "reconcile.stale_working_ttl_secs";
/// How long a resumable lost row (`lost_reason` `host_reboot` /
/// `tmux_server_gone` / `process_died`, with a `claude_session_id`, any kind
/// but `external`)
/// is kept before Phase 2
/// hard-deletes it, counted from `lost_at` (when it was lost) — not extra
/// time added on top of the usual one-cycle grace. Default 14 days. Wired
/// through to `HostReconcile::lost_ttl_cutoff` / `ghost_and_clean_bg_sessions`
/// by Task 6.
pub const SESSIONS_LOST_TTL_SECS: &str = "sessions.lost_ttl_secs";
/// How old `hosts.claude_version_at` may be for the desktop's "Claude older
/// than the newest in the fleet" badge to trust the stored version. Older
/// than this (or never stamped) shows no badge at all: a stale number was
/// the wrong badge on 3 of 4 hosts (ux F-13). Default 24 h.
pub const HEALTH_VERSION_MAX_AGE_SECS: &str = "health.version_max_age_secs";
/// Used percent of `$HOME`'s filesystem at or past which a host reads as
/// `disk_low` in `fleet_health.hosts[]` and on the desktop (hosts F4: two
/// hosts sat at 98 % with no signal). Default 90.
pub const HEALTH_DISK_LOW_PCT: &str = "health.disk_low_pct";
/// Available memory, as a percent of physical, at or under which a host
/// reads as `mem_low` (`fleet_health.hosts[]`, the host row): the floor the
/// auto-restore tick defers under and the operator feed reports. Default 10.
pub const HEALTH_MEM_LOW_PCT: &str = "health.mem_low_pct";
/// CPU busy percent at or over which a host reads as `cpu_saturated`, when
/// two samples in a row say so (one spike is not a busy host). Default 90.
pub const HEALTH_CPU_BUSY_PCT: &str = "health.cpu_busy_pct";
/// Patch releases a host's Claude may trail the fleet's newest fresh
/// version before it reads as `claude_behind` (hosts F3). Default 30.
pub const HEALTH_CLAUDE_MAX_BEHIND: &str = "health.claude_max_behind";
/// Seconds without an accepted hook from a reachable host that has a live
/// session before it reads as `hooks_silent` (hosts F9). Default 1 h.
pub const HEALTH_HOOKS_SILENT_SECS: &str = "health.hooks_silent_secs";
/// Write fleet's two skill dirs even when a git work tree (a dotfiles
/// checkout, hosts F2) tracks files in them. Off: provisioning refuses such
/// a host with `E_INVALID` (decision B-2); untracked or ignored dirs pass.
pub const PROVISION_FORCE_GIT_TREE: &str = "provision.force_git_tree";
/// Install fleet's `ag` launcher on every provisioned host (F2): the
/// embedded tools/ag tree into ~/.local/share/ag and a `cl` command
/// (`claude --yolo`) into ~/.local/bin. Off: provisioning skips it and
/// panes launch `claude` directly unless the host already has `ag`.
pub const PROVISION_INSTALL_AG: &str = "provision.install_ag";
/// How many resumable lost sessions a batch restore resumes in parallel.
/// Read by Task 3's restore path via `get_setting` + `settings::resolve`.
pub const RESTORE_BATCH_SIZE: &str = "restore.batch_size";
/// Pause (ms) between starting each resumed session in a batch restore.
/// Read by Task 3's restore path via `get_setting` + `settings::resolve`.
pub const RESTORE_STAGGER_MS: &str = "restore.stagger_ms";
pub const PLAYBOOK_PRESS_ENTER: &str = "playbooks.press_enter";
/// Pause all (redesign 8.1): every loop that acts on its own skips its
/// passes while on (`service::loops`); the loops that only observe go on.
pub const AUTOMATION_PAUSED: &str = "automation.paused";
/// M15 G3.8: whole USD every routine's runs may spend in one UTC day
/// before no new run starts; `0` is none.
pub const AUTOMATION_DAILY_BUDGET: &str = "automation.daily_budget";
/// Control review F16: a cron routine whose last runs came to `nothing`
/// (`routines::outcome`) doubles the gap to its next fire for each one, up
/// to 6 h (`routines::backoff`). Off: every fire on schedule.
pub const ROUTINES_BACKOFF_ON_NO_CHANGE: &str = "routines.backoff_on_no_change";
/// Control review F16: a cron routine skipped because its account is at
/// its limit holds its next fire until the account's limit resets, rather
/// than skipping again at every scheduled time.
pub const ROUTINES_PAUSE_AT_LIMIT: &str = "routines.pause_at_limit";
/// Orchestration O4–O6: the missions' loop runs at all (the kill switch).
pub const ORCHESTRATOR_ENABLED: &str = "orchestrator.enabled";
/// Orchestration O6: the highest autonomy any mission's loop may take,
/// whatever a mission asks and a grant signs (design §7.1).
pub const ORCHESTRATOR_MAX_LEVEL: &str = "orchestrator.max_level";
/// F3: a mission's review and test runs as one headless `claude -p` run in
/// the implementer's checkout (read-only tools, the test commands only)
/// instead of an interactive session. On by default since lanes L4 (a
/// lane task's review runs on a snapshot of its commit).
pub const ORCHESTRATOR_HEADLESS_CHECKS: &str = "orchestrator.headless_checks";
/// The model [`ORCHESTRATOR_HEADLESS_CHECKS`] runs (one of [`SUMMARY_MODELS`]).
pub const ORCHESTRATOR_HEADLESS_MODEL: &str = "orchestrator.headless_model";
/// A mission run's prompt asks a Claude worker to explore and to review
/// its own diff through subagents (lanes design 2026-10-23, L1). On by
/// default; off leaves the prompt as it was, for comparing the two.
pub const ORCHESTRATOR_RUN_SUBAGENTS: &str = "orchestrator.run_subagents";
/// A mission run's session compiles Rust through `sccache` when its host
/// has it (mission improvements M6, `service::work::build_cache`): a fresh
/// checkout's build reuses what earlier runs compiled. Off by default, an
/// experiment to measure with Missions → Compare.
pub const ORCHESTRATOR_BUILD_CACHE: &str = "orchestrator.build_cache";
/// The mission planner reads the mission's repository (Read, Grep, Glob in
/// its checkout on the planner's host) before it decides, instead of
/// planning from the snapshot alone (lanes design L1). Off by default.
pub const ORCHESTRATOR_PLANNER_READS: &str = "orchestrator.planner_reads";
/// Control's chat sends the option an agent's `choices` card marks
/// `recommended` once nobody has answered for
/// [`CONTROL_AUTO_CONTINUE_MINUTES`]. The countdown runs where the fleet
/// runs (`service::control_continue`), so it works with no window open and
/// fires once; only at "Within your brief" or "Autopilot" (never at "Ask
/// first" or Custom, whatever this setting says).
pub const CONTROL_AUTO_CONTINUE: &str = "control.auto_continue";
pub const CONTROL_AUTO_CONTINUE_MINUTES: &str = "control.auto_continue_minutes";
/// Control's session hears, as one compact `[fleet events]` digest typed at
/// its next idle moment, what changed for the sessions it started or handed
/// work to, the missions it handed off and the fleet's hosts
/// (`service::operator_feed`). Off: it learns only when it asks.
pub const CONTROL_REACT_TO_EVENTS: &str = "control.react_to_events";
/// The fewest seconds between two digests: events in between wait and go
/// out together in the next one.
pub const CONTROL_FEED_MIN_INTERVAL_SECS: &str = "control.feed_min_interval_secs";
/// When Control's own account reaches its limit or its login is signed out,
/// resume Control under another signed-in login with headroom: on its host
/// first, else on another host (`service::operator_account`).
pub const CONTROL_SWITCH_AT_LIMIT: &str = "control.switch_at_limit";
/// The fleet events digest also names a PR Control handed out that
/// conflicts or went red and a handed-off mission that stalled
/// (`service::control_sweep`), so Control fixes or reports it.
pub const CONTROL_SWEEP: &str = "control.sweep";
/// Session care: at "Within your brief" Control restarts a session it
/// started itself (a wedged REPL, or under another login after a limit)
/// without a card, and at "Autopilot" also retires one with
/// `safe_kill_session` (`mcp::guard::OPERATOR_CARE_TOOLS`). Off: both ask.
/// On by default (the owner's choice, 2026-10-20): it acts only at the two
/// positions a person turns on.
pub const CONTROL_SESSION_CARE: &str = "control.session_care";
/// Control review F10: hours without a turn after which Control stops
/// following a session it started or briefed (`service::control_follow`).
pub const CONTROL_FOLLOW_QUIET_HOURS: &str = "control.follow_quiet_hours";
/// Control review F12: every new Control conversation (a start, a restart,
/// a move, a compaction, `/clear`) gets its journal as a `[fleet]` note
/// (`service::control_journal`).
pub const CONTROL_JOURNAL: &str = "control.journal";
pub const PLAYBOOK_OOM_RECREATE: &str = "playbooks.oom_recreate";
/// Recreates the `oom` playbook may run on one session per 24 h
/// (`service::playbooks::OOM_ATTEMPT_WINDOW_SECS`). `0` refuses every
/// recreate while keeping the refusals on the timeline.
pub const PLAYBOOK_OOM_MAX_ATTEMPTS: &str = "playbooks.oom_max_attempts";
/// Autofix (service/autofix): apply fixes marked safe without asking.
pub const AUTOFIX_AUTO_SAFE: &str = "autofix.auto_safe";
/// Autofix: attempts per episode before a safe fix waits for a person.
pub const AUTOFIX_MAX_ATTEMPTS: &str = "autofix.max_attempts";
pub const AUTOFIX_DETECTOR_OPERATOR: &str = "autofix.detector.operator_unbound";
pub const AUTOFIX_DETECTOR_HOST: &str = "autofix.detector.host";
pub const AUTOFIX_DETECTOR_MCP_ENTRY: &str = "autofix.detector.host_mcp_entry";
pub const AUTOFIX_DETECTOR_STUCK: &str = "autofix.detector.stuck";
/// Bring a session back on its own when the host killed its process (out of
/// memory, oomd), its tmux server went or the host rebooted
/// (`service::auto_restore`). Off: such sessions wait for a person's Restore.
pub const RECOVERY_AUTO_RESTORE: &str = "recovery.auto_restore";
/// Seconds after `lost_at` before the auto-restore tick acts: long enough
/// for a reboot or a lost tmux server to be classified as one (a later pass
/// relabels the row) and for the memory that killed it to settle.
pub const RECOVERY_GRACE_SECS: &str = "recovery.grace_secs";
/// Automatic restores one session may get per 24 h
/// (`service::auto_restore::ATTEMPT_WINDOW_SECS`); failures count. `0`
/// stops every attempt while the toggle keeps recording why.
pub const RECOVERY_MAX_ATTEMPTS: &str = "recovery.max_attempts";
/// Memory pressure (0–100: Linux PSI `some avg10`, macOS's level) at or
/// over which the auto-restore tick defers on a host. systemd-oomd kills a
/// whole cgroup past its own limit (50 % by default), so restoring into a
/// host already at a fifth of that only feeds the next kill (2026-10-16:
/// twenty-five resumes in three minutes, then oomd took the tmux server).
/// Default 20.
pub const RECOVERY_MAX_MEM_PRESSURE: &str = "recovery.max_mem_pressure";
/// Agents (`service::agents`): seconds between two polls of one rule;
/// `0` stops every agent's polling.
pub const AGENTS_POLL_INTERVAL_SECS: &str = "agents.poll_interval_secs";
/// Agents: jobs that run at once, every agent together.
pub const AGENTS_MAX_CONCURRENT: &str = "agents.max_concurrent";
/// Agents: runs one job may get before a failure is final.
pub const AGENTS_MAX_RETRIES: &str = "agents.max_retries";
pub const GC_ENABLED: &str = "gc.enabled";
pub const GC_BG_IDLE_SECS: &str = "gc.bg_idle_secs";
pub const GC_SHELL_IDLE_SECS: &str = "gc.shell_idle_secs";
pub const GC_WORK_IDLE_SECS: &str = "gc.work_idle_secs";
pub const GC_SWEEP_INTERVAL_SECS: &str = "gc.sweep_interval_secs";
/// How long a lost `external` row (a Claude fleet only observes, never
/// resumable) is kept before Phase 2 deletes it — long enough for the
/// desktop that owns it to restart, no longer. `0` reaps it on the next pass.
pub const GC_EXTERNAL_LOST_TTL_SECS: &str = "gc.external_lost_ttl_secs";
/// Opt-in reconcile-tick repair: re-adds deleted worktrees without anyone
/// opening them. Dropping a stale entry first (tick or click) always needs
/// the vanished-directory guard, including the parent fingerprint match.
pub const REPAIR_AUTO_ON_TICK: &str = "repair.auto_on_tick";
pub const REPAIR_TICK_INTERVAL_SECS: &str = "repair.tick_interval_secs";
/// Per-host projects root, one JSON map (host alias → path). A host with no
/// entry falls back to `$CLAUDE_FLEET_PROJECTS_BASE` (local only), then to the
/// layout default. See `service::projects::project_base_for`.
pub const PROJECTS_BASE_PATH: &str = "projects.base_path";
/// `github` (`<root>/<owner>/<repo>`) or `flat` (`<root>/<repo>`): where a
/// repository sits under the projects root. It does NOT choose the worktree
/// subdir inside a repo (`.worktrees/` vs `.claude/worktrees/`).
pub const PROJECTS_LAYOUT: &str = "projects.layout";

/// Derived, read-only entry `read_all` adds next to the registered keys: the
/// JSON map of host alias → resolved projects root, so the Settings dialog
/// can preview env/default fallbacks it cannot compute itself. Not in
/// `SPECS`, so `set` refuses it.
pub const PROJECTS_RESOLVED_BASE: &str = "projects.resolved_base";

/// Derived, read-only: `$CLAUDE_FLEET_PROJECTS_BASE` as the app sees it
/// (trimmed), or `""` when unset. Lets the Settings dialog preview the local
/// fallback for a layout that is not saved yet.
pub const PROJECTS_LOCAL_ENV_BASE: &str = "projects.local_env_base";

const LAYOUTS: &[&str] = &["github", "flat"];

/// Open tasks older than this (from start, else creation) are failed by the
/// liveness sweep. `0` disables the TTL.
pub const TASKS_MAX_AGE_SECS: &str = "tasks.max_age_secs";

/// Largest transcript (MiB) `move_session` copies (`E_MOVE_TOO_LARGE`
/// above it).
pub const MOVE_MAX_TRANSCRIPT_MB: &str = crate::service::move_session::SETTING_MAX_TRANSCRIPT_MB;
/// Upper bound for [`MOVE_MAX_TRANSCRIPT_MB`]: the copy is held in memory.
pub const MOVE_MAX_TRANSCRIPT_MB_MAX: u64 = 4096;

/// File downloads: one file's ceiling, everything kept together, and how
/// long a copy is kept (`service::downloads`).
pub const DOWNLOADS_MAX_FILE_MB: &str = "downloads.max_file_mb";
pub const DOWNLOADS_MAX_TOTAL_MB: &str = "downloads.max_total_mb";
pub const DOWNLOADS_KEEP_SECS: &str = "downloads.keep_secs";

/// Voice relay: the master switch, the longest recording, and how long a
/// session's microphone claim idles before it releases itself.
pub const VOICE_ENABLED: &str = "voice.enabled";
pub const VOICE_MAX_CAPTURE_SECS: &str = "voice.max_capture_secs";
pub const VOICE_CLAIM_TTL_SECS: &str = "voice.claim_ttl_secs";

/// Upper bound for [`MOVE_MAX_BUNDLE_MB`]: the bundle is relayed through the
/// orchestrator in 8 MiB chunks via a private temp file, so this bounds relay
/// time and temp-disk use on the orchestrator and both hosts, not memory.
pub const MOVE_MAX_BUNDLE_MB_MAX: u64 = 4096;
/// Upper bound for [`MOVE_IGNORED_ENTRY_KB`]: no practical I/O constraint.
pub const MOVE_IGNORED_ENTRY_KB_MAX: u64 = 1_048_576;
/// Upper bound for [`MOVE_IGNORED_TOTAL_MB`]: one transfer's payload.
pub const MOVE_IGNORED_TOTAL_MB_MAX: u64 = 1024;
/// Upper bound for [`MOVE_MAX_SESSION_STATE_MB`]: one transfer's payload.
pub const MOVE_MAX_SESSION_STATE_MB_MAX: u64 = 4096;
/// Upper bound for [`MOVE_WAIT_MAX_MINS`]: a week.
pub const MOVE_WAIT_MAX_MINS_MAX: u64 = 10_080;

/// Largest git bundle (MiB) `move_session` relays (`E_MOVE_TOO_LARGE` above it).
pub const MOVE_MAX_BUNDLE_MB: &str = crate::service::move_session::carry::SETTING_MAX_BUNDLE_MB;
/// Largest single git-ignored entry (KiB) `move_session` carries; bigger ones
/// are reported as left behind.
pub const MOVE_IGNORED_ENTRY_KB: &str =
    crate::service::move_session::carry::SETTING_IGNORED_ENTRY_KB;
/// Total git-ignored payload (MiB) `move_session` carries.
pub const MOVE_IGNORED_TOTAL_MB: &str =
    crate::service::move_session::carry::SETTING_IGNORED_TOTAL_MB;
/// Largest per-session Claude directory (MiB) `move_session` carries; the
/// biggest files stay behind above it.
pub const MOVE_MAX_SESSION_STATE_MB: &str =
    crate::service::move_session::claude_state::SETTING_MAX_SESSION_STATE_MB;

/// Longest a "transfer when it finishes" wait runs before it is given up on
/// (minutes), counted from when the wait began.
pub const MOVE_WAIT_MAX_MINS: &str = "move.wait_max_mins";

/// Collect per-session token usage from Claude transcripts (Wave 5 G1).
/// Percent used of an account's tighter window at which starting a session
/// on it asks first and offers the login with headroom (redesign step 4.4,
/// `service::account_limits`).
pub const ACCOUNTS_PAUSE_AT: &str = "accounts.pause_at";
/// Resume a session whose account ran out under the login on its host with
/// the most headroom, without asking (`service::account_switch`). The
/// fleet's switch; each person can still turn it off for their own sessions
/// (`people.auto_switch_account`, migration 187).
pub const ACCOUNTS_AUTO_SWITCH: &str = "accounts.auto_switch";
/// With [`ACCOUNTS_AUTO_SWITCH`], move an idle session once its account
/// passes `accounts.pause_at`, not only once it is out.
pub const ACCOUNTS_AUTO_SWITCH_EARLY: &str = "accounts.auto_switch_early";
pub const USAGE_ENABLED: &str = "usage.enabled";
/// Copy conversation text into the hub's search index, so a search finds
/// what was said in any session (search phase 3, `service::search_index`).
/// Off by default: it stores transcript text on the hub, which nothing else
/// does.
pub const SEARCH_INDEX_TRANSCRIPTS: &str = "search.index_transcripts";
/// Days of conversation text the search index keeps.
pub const SEARCH_TRANSCRIPT_DAYS: &str = "search.transcript_days";
/// Seconds between usage passes (one batched script per host). `0` stops
/// collection.
pub const USAGE_INTERVAL_SECS: &str = "usage.interval_secs";
/// Per-model price overrides for the estimated cost; see
/// `service::usage::BUILTIN_PRICES`.
pub const USAGE_PRICES_JSON: &str = "usage.prices_json";

/// Newest `error_reports` rows kept; pruned on every insert.
pub const REPORTS_MAX_ROWS: &str = "reports.max_rows";
/// Rows older than this are swept on the tick; `0` disables the age sweep.
pub const REPORTS_MAX_AGE_SECS: &str = "reports.max_age_secs";

/// Percent of the context window at or past which a session counts as
/// `context_red` in `fleet_health`, reads `context_full` in
/// `needs_attention`, and draws red on the desktop. One number for all
/// three (ux F-09: the hub said 85 while the desktop said 70/90).
pub const HEALTH_CONTEXT_RED_PCT: &str = "health.context_red_pct";

/// Retention (work graph M12.3, `store::work_retention`): days a work
/// journal row is kept once nothing live points at it. `0` keeps forever.
pub const WORK_RETENTION_JOURNAL_DAYS: &str = "work.retention.journal_days";
/// Retention: days a DONE tracker item no link names is kept. `0` forever.
pub const WORK_RETENTION_TRACKER_ITEMS_DAYS: &str = "work.retention.tracker_items_days";
/// Retention: days a work-graph timeline event (handover, nudge, tidy) is
/// kept; the newest of each kind per session always stays. `0` forever.
pub const WORK_RETENTION_TIMELINE_WORK_EVENTS_DAYS: &str =
    "work.retention.timeline_work_events_days";
/// M2's journal window, superseded by [`WORK_RETENTION_JOURNAL_DAYS`] and no
/// longer writable. While the new key is unset, a stored `0` still keeps
/// forever and a longer window still stands (`service::work::retention`).
pub const LEGACY_WORK_JOURNAL_DAYS: &str = "work.journal_days";
/// How far back (days) the sidebar looks for work that has only ended
/// sessions, so reopened work has a group to show in.
pub const WORK_RECENT_DAYS: &str = "work.recent_days";
/// Seconds between tracker sync passes (work graph M3); `0` turns the sync
/// off. Values under a minute are raised to one.
pub const WORK_SYNC_INTERVAL_SECS: &str = "work.sync_interval_secs";
/// How long `work { action: describe }` serves a description it already
/// fetched. `0` turns the cache off — every ask is one tracker call. Swept
/// with the tracker items (`service::work::retention`), at a fixed 30-day
/// floor when `work.retention.tracker_items_days` is `0`.
pub const WORK_DESCRIBE_CACHE_SECS: &str = "work.describe_cache_secs";

/// Project ids whose branch keys are trusted (work graph M4, rule R3): a
/// sole branch key there links automatically, with Undo; elsewhere it is a
/// pre-selected suggestion. Set by the popover's checkbox, or automatically
/// after three branch suggestions confirmed in a project.
pub const WORK_TRUSTED_BRANCH_PROJECTS: &str = "work.trusted_branch_projects";
/// Keep a ±40-character, redacted snippet of the prompt around a detected
/// key as evidence (work graph M4). Off keeps only the matched text.
pub const WORK_EVIDENCE_SNIPPETS: &str = "work.evidence_snippets";
/// SessionStart hands Claude the linked ticket's context (work graph M4.5,
/// decision D5). Off until measured: turning it on makes the SessionStart
/// hook synchronous, which can add up to ~2 s to a start when the hub is
/// down. Takes effect when the hooks are next installed.
pub const WORK_SESSION_START_CONTEXT: &str = "work.session_start_context";
/// The classification nudge (work graph M4.6): after three turns with no
/// link, and with at most five candidates in scope, one prompt per
/// conversation carries a short note asking Claude to name its work
/// (`work_link { source: agent_inferred }` — only ever a suggestion). Off by
/// default: it spends context on a guess. Read on every prompt.
pub const WORK_CLASSIFY_NUDGE: &str = "work.classify_nudge";
/// Whether an organisation's plain members (not only its admins) create and
/// change the team's sprints and releases (owner decision 2026-10-10). Off by
/// default; a viewer never does, and anyone may keep personal ones.
pub const WORK_MEMBERS_PLAN_SPRINTS: &str = "work.members_plan_sprints";
/// The model a dead session's on-demand summary runs on (work graph M13.4c,
/// decisions D10 / D27), on the session's own host and account. A choice of
/// Claude Code's model aliases, never free text: it ends up in a command.
pub const WORK_SUMMARY_MODEL: &str = "work.summary_model";
/// The aliases [`WORK_SUMMARY_MODEL`] accepts.
pub const SUMMARY_MODELS: &[&str] = &["haiku", "sonnet", "opus"];
/// The model context help runs on (`service::context_help`): a person's
/// question at a shell or composer prompt line, answered on the session's
/// own host and account. One of [`SUMMARY_MODELS`]; Haiku by default.
pub const WORK_HELP_MODEL: &str = "work.help_model";

// ── writing help (gap plan G4.6): each LLM draft is off until turned on ──
/// Files › Changed drafts a commit message from the staged diff
/// (`service::drafts`).
pub const WORK_DRAFT_COMMIT_MESSAGES: &str = "work.draft_commit_messages";
/// A start drafts the agent's brief from its ticket
/// (`work::brief_draft`).
pub const WORK_DRAFT_BRIEFS: &str = "work.draft_briefs";
/// New task drafts the title from the notes (`work::title_draft`).
pub const WORK_DRAFT_TASK_TITLES: &str = "work.draft_task_titles";
/// Finish drafts a mission's release note from its merged PRs
/// (`work::orchestrate::drafts::release_note`), and a stuck mission's
/// triage card drafts its words (`work::orchestrate::triage`).
pub const WORK_DRAFT_RELEASE_NOTES: &str = "work.draft_release_notes";
/// Today drafts the morning brief from the day's digest
/// (`work::orchestrate::drafts::brief`).
pub const WORK_DRAFT_MORNING_BRIEF: &str = "work.draft_morning_brief";
/// A dashboard's summary widget writes its paragraph
/// (`work::orchestrate::drafts::dashboard_summary`).
pub const WORK_DASHBOARD_SUMMARY: &str = "work.dashboard_summary";
/// A watched session's "Since 13:20" catch-up summary
/// (`service::watch_summary`).
pub const WORK_CATCH_UP_SUMMARIES: &str = "work.catch_up_summaries";
/// Context help at a shell or composer prompt line
/// (`service::context_help`).
pub const WORK_CONTEXT_HELP: &str = "work.context_help";
/// The prompt tuner at the composer and a routine's prompt field
/// (`service::prompt_tune`).
pub const WORK_PROMPT_TUNE: &str = "work.prompt_tune";

/// Every Writing help toggle, in the order Settings lists them.
pub const WRITING_HELP_TOGGLES: &[&str] = &[
    WORK_DRAFT_COMMIT_MESSAGES,
    WORK_DRAFT_BRIEFS,
    WORK_DRAFT_TASK_TITLES,
    WORK_DRAFT_RELEASE_NOTES,
    WORK_DRAFT_MORNING_BRIEF,
    WORK_DASHBOARD_SUMMARY,
    WORK_CATCH_UP_SUMMARIES,
    WORK_CONTEXT_HELP,
    WORK_PROMPT_TUNE,
];

/// The Writing help toggles that are on, by key (review w19-2): what
/// `fleet_health.writing_help` tells every device, including one that may
/// not read the fleet's settings.
pub fn writing_help_on(s: &Store) -> Vec<String> {
    WRITING_HELP_TOGGLES
        .iter()
        .filter(|k| get_bool(s, k))
        .map(|k| (*k).to_string())
        .collect()
}

/// Task attachments: the largest file a task takes, in MiB (at most
/// [`crate::store::ATTACHMENT_MAX_MB_CEILING`], what the desktop↔hub
/// transport carries).
pub const WORK_ATTACHMENT_MAX_MB: &str = "work.attachment_max_mb";

/// [`WORK_ATTACHMENT_MAX_MB`] in bytes.
pub fn attachment_max_bytes(s: &Store) -> usize {
    let mb = get_string(s, WORK_ATTACHMENT_MAX_MB)
        .parse::<u64>()
        .unwrap_or(10)
        .clamp(1, crate::store::ATTACHMENT_MAX_MB_CEILING);
    (mb as usize) * 1024 * 1024
}

/// Tidy-up (work graph M7): a session whose linked item has been done at
/// least this many days (and that is idle, below) is suggested for tidying.
pub const WORK_TIDY_DONE_DAYS: &str = "work.tidy_done_days";
/// Tidy-up: how long a session must have been idle before any reason
/// suggests it.
pub const WORK_TIDY_IDLE_HOURS: &str = "work.tidy_idle_hours";
/// Tidy-up (work graph M11.3): a session with no work linked is suggested
/// (`idle_unlinked`) once it has been idle, and unprompted, this many days.
/// Never acted on by auto-tidy (D19).
pub const WORK_TIDY_IDLE_UNLINKED_DAYS: &str = "work.tidy_idle_unlinked_days";
/// Auto-tidy: the GC sweep acts on the tidy candidates of the allowed
/// reasons (below) by itself — safe kill or archive only, never a plain
/// kill. Off by default: tidy-up only suggests.
pub const WORK_AUTO_TIDY: &str = "work.auto_tidy";
/// The reasons auto-tidy may act on.
pub const WORK_AUTO_TIDY_REASONS: &str = "work.auto_tidy_reasons";
/// What [`WORK_AUTO_TIDY_REASONS`] may name: the reasons whose action is a
/// safe kill. A duplicate worktree is only ever plain-killed and a ghost is
/// never killed, so neither is automatic.
pub const AUTO_TIDY_REASONS: &[&str] = &["done_idle", "pr_merged_idle", "not_planned"];

// ── asset catalog scan tick (Assets S1a; `service::catalog::scan_tick`) ──
/// Assets S1a: how often the catalog scan tick checks for stale hosts.
pub const CATALOG_SCAN_CHECK_SECS: &str = "catalog.scan_check_secs";
/// A host whose newest inventory row is older than this is rescanned.
pub const CATALOG_SCAN_MAX_AGE_SECS: &str = "catalog.scan_max_age_secs";

// ── asset changesets (Assets M4; `service::catalog::changesets`) ──
/// SB6 / spec *Automatic (no card)*: after every scan-tick pass, hide
/// internals, build changeset cards, and apply additive sync ops on layers
/// already rolled out once. On by default.
pub const CATALOG_AUTO: &str = "catalog.auto";
/// SB4: push each catalog a changeset card commits to, right after it
/// applies (or is undone). Off by default.
pub const CATALOG_AUTO_PUSH: &str = "catalog.auto_push";

// ── decisions (Jev evaluation, D35-D37; `service::decide`) ──
/// The kill switch: with it off no decision-model call is ever made. Off by
/// default; the Settings dialog's "Decisions (Jev)" toggle.
pub const DECIDE_JEV_ENABLED: &str = "decide.jev.enabled";
/// `status_map`'s mode (Asana section → status category proposals).
pub const DECIDE_JEV_STATUS_MAP: &str = "decide.jev.status_map";
/// `work_link`'s mode (choosing a work item for an unlinked session).
pub const DECIDE_JEV_WORK_LINK: &str = "decide.jev.work_link";
/// `start_project`'s mode (pre-selecting the repository of a task's first
/// start, K1).
pub const DECIDE_JEV_START_PROJECT: &str = "decide.jev.start_project";
/// `sibling_repos`' mode (pre-ticking the sibling repository a ticket start
/// also needs, N3).
pub const DECIDE_JEV_SIBLING_REPOS: &str = "decide.jev.sibling_repos";
/// `host_placement`'s mode (pre-selecting the host of a project's new
/// session when no rule or number decides, N5).
pub const DECIDE_JEV_HOST_PLACEMENT: &str = "decide.jev.host_placement";
/// `quick_answer`'s mode (J5: the likely option first in an agent's
/// question or a chat form, redesign step 10.9).
pub const DECIDE_JEV_QUICK_ANSWER: &str = "decide.jev.quick_answer";
/// `adopt_target`'s mode (prefilling the project of a pane fleet did not
/// start, N4).
pub const DECIDE_JEV_ADOPT_TARGET: &str = "decide.jev.adopt_target";
/// `restore_target`'s mode (prefilling the project of a found
/// conversation, J10).
pub const DECIDE_JEV_RESTORE_TARGET: &str = "decide.jev.restore_target";
/// `duplicate`'s mode (flagging a proposed task that may duplicate an
/// existing one, K4).
pub const DECIDE_JEV_DUPLICATE: &str = "decide.jev.duplicate";
/// `work_placement`'s mode (proposing a Work-view group for a task nobody
/// placed, K5).
pub const DECIDE_JEV_WORK_PLACEMENT: &str = "decide.jev.work_placement";
/// `related_session`'s mode (noticing another session of the same person
/// on the same work, N1).
pub const DECIDE_JEV_RELATED_SESSION: &str = "decide.jev.related_session";
/// `control_route`'s mode (K2: where a message typed in Control goes,
/// redesign step 9.9).
pub const DECIDE_JEV_CONTROL_ROUTE: &str = "decide.jev.control_route";
/// `summary_check`'s mode (checking a watcher's summary against the
/// transcript before it shows, J9).
pub const DECIDE_JEV_SUMMARY_CHECK: &str = "decide.jev.summary_check";
/// `turn_outcome`'s mode (J2: what a turn came to when hooks said nothing,
/// read from the pane tail). Needs the reply-text consent (D48) on top.
pub const DECIDE_JEV_TURN_OUTCOME: &str = "decide.jev.turn_outcome";
/// `mission_triage`'s mode (K3: a stuck mission's outcome and next step,
/// redesign step 9.10).
pub const DECIDE_JEV_MISSION_TRIAGE: &str = "decide.jev.mission_triage";
/// `routine_run_outcome`'s mode (N6: what a finished routine run came to
/// when its exit and the rules say nothing, read from the pane tail). Needs
/// the reply-text consent (D48) on top.
pub const DECIDE_JEV_ROUTINE_RUN_OUTCOME: &str = "decide.jev.routine_run_outcome";
/// `pr_triage`'s mode (what a PR shepherd episode most likely needs).
pub const DECIDE_JEV_PR_TRIAGE: &str = "decide.jev.pr_triage";
/// `main_ticket`'s mode (J6: the main ticket among several keys a
/// session's prompt names, redesign step 6.8).
pub const DECIDE_JEV_MAIN_TICKET: &str = "decide.jev.main_ticket";
/// `tracker_duplicate`'s mode (J7: a local task that may be the same work
/// as a tracker ticket, redesign step 6.8).
pub const DECIDE_JEV_TRACKER_DUPLICATE: &str = "decide.jev.tracker_duplicate";
/// `resume_or_new`'s mode (N2: resume a past session of the work key the
/// New session dialog plans, or start fresh; gap plan G7.10).
pub const DECIDE_JEV_RESUME_OR_NEW: &str = "decide.jev.resume_or_new";
/// `limit_switch`'s mode: which login an out-of-credit session resumes
/// under when `accounts.auto_switch` switches it (`service::account_switch`).
pub const DECIDE_JEV_LIMIT_SWITCH: &str = "decide.jev.limit_switch";
/// `restore_timing`'s mode: whether a session the host killed is resumed
/// now, held back while its host is loaded, or moved
/// (`service::auto_restore`, `decide::restore_timing`).
pub const DECIDE_JEV_RESTORE_TIMING: &str = "decide.jev.restore_timing";
/// `stuck_triage`'s mode: what would get a session past a screen Jev read
/// as stuck when no pane rule knows it (autofix's `stuck.ai`,
/// `decide::stuck_triage`). Sends the screen tail: reply-text consent too.
pub const DECIDE_JEV_STUCK_TRIAGE: &str = "decide.jev.stuck_triage";
/// What a feature's mode may be: the store's `decision_runs.mode` words
/// (one list; `decide::FeatureMode` and the TS mirror are tied to it by
/// `the_mode_vocabulary_is_the_stores`). `auto` is not offered: no feature
/// has passed acceptance (D36).
pub const DECIDE_MODES: &[&str] = crate::store::DECISION_MODES;

// ── update.* (application updates, update-channel design §7.3) ──
/// The release track the hub follows for its fleet.
pub const UPDATE_TRACK: &str = "update.track";
/// `dev` is every green `main` push, the desktop too; `nightly` is those of
/// them at most one every two hours (nightly.yml); `src/lib/fleet_settings.ts`
/// keeps the same list.
pub const UPDATE_TRACKS: &[&str] = &["stable", "beta", "nightly", "dev"];
/// Per component: `manual` (only pins), `notify` (offer), `automatic`
/// (install at the next quiet point).
pub const UPDATE_HUB_MODE: &str = "update.hub.mode";
pub const UPDATE_AGENT_MODE: &str = "update.agent.mode";
pub const UPDATE_DESKTOP_MODE: &str = "update.desktop.mode";
/// A phone never installs silently, so it has no `automatic`.
pub const UPDATE_MOBILE_MODE: &str = "update.mobile.mode";
pub const UPDATE_MODES: &[&str] = &["manual", "notify", "automatic"];
pub const UPDATE_MOBILE_MODES: &[&str] = &["manual", "notify"];

/// The notifications matrix (Orbit Fleet 11.9): for each channel, the
/// session states that reach it. Stored on the hub so the desktop and the
/// phone read the same answer.
pub const NOTIFY_DESKTOP: &str = "notify.desktop";
pub const NOTIFY_PHONE: &str = "notify.phone";
pub const NOTIFY_SOUND: &str = "notify.sound";
/// Quiet hours: no notification on any channel inside this daily range
/// except for the states in `notify.quiet_except`.
pub const NOTIFY_QUIET_HOURS: &str = "notify.quiet_hours";
pub const NOTIFY_QUIET_EXCEPT: &str = "notify.quiet_except";
/// The states a notification is about, in the matrix's row order.
pub const NOTIFY_STATES: &[&str] = &["needs_you", "failed", "blocked", "done", "routine_failed"];
pub const NOTIFY_STATE_LABELS: &[(&str, &str)] = &[
    ("needs_you", "Needs you"),
    ("failed", "Failed"),
    ("blocked", "Blocked"),
    ("done", "Done"),
    ("routine_failed", "Routine run failed"),
];
/// How often the hub re-reads the channel, and clients re-check.
pub const UPDATE_CHECK_INTERVAL_SECS: &str = "update.check_interval_secs";
pub const UPDATE_CHECK_INTERVAL_MIN_SECS: u64 = 900;
/// A daily `HH:MM-HH:MM` range in UTC inside which an `automatic` component
/// installs (decide rule 6); `""` = any time. An offer to a person is not held.
pub const UPDATE_WINDOW: &str = "update.window";
/// How long a rollout wave soaks before the next one opens (S9).
pub const UPDATE_ROLLOUT_WAVE_SECS: &str = "update.rollout_wave_secs";
pub const UPDATE_ROLLOUT_WAVE_MIN_SECS: u64 = 300;
/// Serve the release files the hub's verified manifests list at
/// `/update/artifact/<sha256>` (S9), for targets that cannot reach GitHub.
pub const UPDATE_MIRROR: &str = "update.mirror";
/// Sessions and items with no org may be sent too (D31). Off by default.
pub const DECIDE_JEV_UNASSIGNED: &str = "decide.jev.unassigned";
/// D48: sessions with no org may send reply text (J2) too, on top of
/// [`DECIDE_JEV_UNASSIGNED`]. Off by default.
pub const DECIDE_JEV_UNASSIGNED_REPLY: &str = "decide.jev.unassigned_reply";
/// One call's whole budget, in milliseconds.
pub const DECIDE_JEV_TIMEOUT_MS: &str = "decide.jev.timeout_ms";
/// Consecutive failed calls that open the circuit breaker.
pub const DECIDE_JEV_BREAKER_FAILURES: &str = "decide.jev.breaker_failures";
/// How long an open breaker refuses calls, in seconds.
pub const DECIDE_JEV_BREAKER_OPEN_SECS: &str = "decide.jev.breaker_open_secs";
/// Input tokens the decision model may be sent per UTC day (`0` = none).
pub const DECIDE_JEV_DAILY_TOKEN_BUDGET: &str = "decide.jev.daily_token_budget";
/// Org administration phase C: the estimated spend (whole USD) an org's
/// sessions may reach in a UTC day / calendar month before fleet warns; `0`
/// is none. Per org.
pub const BUDGET_ORG_DAILY_USD: &str = "budget.org_daily_usd";
pub const BUDGET_ORG_MONTHLY_USD: &str = "budget.org_monthly_usd";
/// The model version a request names. Pinned by default: TypeSafe advises
/// pinning when thresholds are tuned against a version.
pub const DECIDE_JEV_MODEL: &str = "decide.jev.model";
/// What [`DECIDE_JEV_MODEL`] may be (never free text: it goes on the wire).
pub const DECIDE_JEV_MODELS: &[&str] = &["jev-1.13.0", "jev-latest"];
/// Days a `decision_runs` row is kept (`0` = forever).
pub const DECIDE_RETENTION_DAYS: &str = "decide.retention_days";
/// Days an admin event (`store::admin_events`, the identity audit log) is
/// kept (`0` = forever); swept by `service::gc`.
pub const AUDIT_RETENTION_DAYS: &str = "auth.audit_retention_days";
/// Days a paired device may go unused before its token stops resolving
/// (`0` = never; identity sub-project 1). Peer and updater tokens never
/// expire. Decided per request in `mcp::authorize`.
pub const DEVICE_TOKEN_TTL_DAYS: &str = "auth.device_token_ttl_days";
/// Days after pairing a device's token stops resolving, used or not
/// (`0` = off).
pub const DEVICE_TOKEN_MAX_AGE_DAYS: &str = "auth.device_token_max_age_days";
/// Not a registered setting: the Unix second migration 183 started every
/// existing token's idle clock, so the upgrade signs nobody out.
pub const DEVICE_TOKEN_TTL_SINCE: &str = "auth.device_token_ttl_since";
/// A second opinion: every question a use case in `shadow` or `assist`
/// asks Jev is also asked of Claude in print mode on
/// [`DECIDE_HAIKU_HOST`], and its answer recorded beside Jev's (provider
/// `haiku`, mode `shadow`). Nothing acts on it. Off by default.
pub const DECIDE_HAIKU_SHADOW: &str = "decide.haiku.shadow";
/// The host whose Claude account answers the second opinion (`""`: none,
/// so nothing is asked).
pub const DECIDE_HAIKU_HOST: &str = "decide.haiku.host";
/// The model the second opinion asks (one of [`SUMMARY_MODELS`]).
pub const DECIDE_HAIKU_MODEL: &str = "decide.haiku.model";
/// Second-opinion calls per UTC day (`0` = none).
pub const DECIDE_HAIKU_DAILY_CALLS: &str = "decide.haiku.daily_calls";
/// Per-feature confidence floors fitted from person-labelled runs
/// (`service::decide::floor`), as JSON; `""` = none. Written by `fleet-hub
/// decide floor fit --apply`; a value `decide::floor::parse` refuses is
/// refused.
pub const DECIDE_JEV_FLOORS: &str = "decide.jev.floors";

/// What `hub.tls` holds (`fleet-hub`'s `TlsMode`).
pub const HUB_TLS_MODES: &[&str] = &["off", "cert"];

/// Every editable setting. Order is the display order.
pub const SPECS: &[Spec] = &[
    Spec::new(
        RECONCILE_INTERVAL_SECS,
        "20",
        Kind::Secs,
        "Reconcile interval",
        "Seconds between background reconcile passes, which refresh session state on every host. Everything fleet does by itself runs after a pass: recovery, stuck-session fixes, queued prompts, cleanup, usage and budgets, autofix, account switching, agents. 0 stops all of that too.",
    )
    .unit(Unit::Seconds)
    .zero("off")
    .restart(Restart::App)
    .tags(&[Tag::Advanced]),
    Spec::new(
        RECONCILE_STALE_WORKING_SECS,
        "1800",
        Kind::Secs,
        "Stale working timeout",
        "How long a working session may go without a hook, a turn, transcript growth or pane output before it reads idle.",
    )
    .unit(Unit::Seconds)
    .zero("never")
    .tags(&[Tag::Advanced]),
    Spec::new(
        RECONCILE_STALE_WORKING_TTL_SECS,
        "86400",
        Kind::Secs,
        "Stale mark lifts after",
        "How long a session marked stale asks for a look before the tick lifts the mark on its own. An attach or any hook lifts it sooner.",
    )
    .unit(Unit::Hours)
    .zero("never by age")
    .tags(&[Tag::Advanced]),
    Spec::new(
        SESSIONS_LOST_TTL_SECS,
        "1209600",
        Kind::Secs,
        "Keep lost sessions",
        "How long a resumable session lost to a host reboot, the tmux server exiting or its process being killed (out of memory) is kept before it is deleted, counted from when it was lost.",
    )
    .unit(Unit::Hours)
    .zero("removed on the next pass"),
    Spec::new(
        RESTORE_BATCH_SIZE,
        "4",
        Kind::Int { min: 1, max: 16 },
        "Concurrent restores",
        "Sessions resumed in parallel by Restore lost sessions.",
    )
    .unit(Unit::Count),
    Spec::new(
        RESTORE_STAGGER_MS,
        "3000",
        Kind::Int { min: 0, max: 60000 },
        "Delay between restores",
        "Pause between starting each resumed session in a batch restore.",
    )
    .unit(Unit::Ms)
    .tags(&[Tag::Advanced]),
    Spec::new(
        AUTOMATION_PAUSED,
        "false",
        Kind::Bool,
        "Pause all automation",
        "Stop every background job that acts on its own: missions, garbage collection, playbooks, repairs, tracker, catalog and folder syncs, and host refreshes. Reconcile, usage and update checks keep running, and health shows each job as paused.",
    ),
    Spec::new(
        AUTOMATION_DAILY_BUDGET,
        "0",
        Kind::Int {
            min: 0,
            max: 1_000_000,
        },
        "Routines daily budget",
        "What every routine's runs together may spend in one UTC day. Once they have spent it no routine starts a run, Run now included, until the next day. A run already going finishes.",
    )
    .unit(Unit::Usd)
    .zero("no limit"),
    Spec::new(
        ROUTINES_BACKOFF_ON_NO_CHANGE,
        "false",
        Kind::Bool,
        "Back off when nothing changes",
        "A scheduled routine whose last runs found nothing to do waits twice as long before each next run, up to 6 hours. A run that does work brings the schedule back.",
    ),
    Spec::new(
        ROUTINES_PAUSE_AT_LIMIT,
        "true",
        Kind::Bool,
        "Wait for the limit to reset",
        "A scheduled routine whose account is at its usage limit waits until the limit resets instead of skipping at every scheduled time.",
    ),
    Spec::new(
        ORCHESTRATOR_ENABLED,
        "true",
        Kind::Bool,
        "Mission loop",
        "Let active missions take their next steps: keep their cards and brakes current and, under a person's grant, run what is ready. Off stops every mission's loop at once.",
    ),
    Spec::new(
        ORCHESTRATOR_MAX_LEVEL,
        "1",
        Kind::Int { min: 0, max: 3 },
        "Highest mission autonomy",
        "The most any mission's loop may do on its own, whatever the mission asks and its grant signs. 0: the loop only keeps the cards; 1: it also asks the planner, and a person presses every step; 2: runs, retries, reviews and closes within a grant; 3: also creates the planner's tasks.",
    )
    .unit(Unit::Count),
    Spec::new(
        ORCHESTRATOR_HEADLESS_CHECKS,
        "true",
        Kind::Bool,
        "Headless reviews and tests",
        "Run a mission's review and its test commands as one Claude run in the implementer's checkout, with read-only tools and only those commands, instead of opening a session for each. Falls back to a session when the checkout moved or a command is not a plain one.",
    )
    .tags(&[Tag::Experimental]),
    Spec::new(
        ORCHESTRATOR_HEADLESS_MODEL,
        "sonnet",
        Kind::Choice(SUMMARY_MODELS),
        "Headless check model",
        "The Claude model headless reviews and tests run.",
    )
    .tags(&[Tag::Experimental, Tag::Advanced]),
    Spec::new(
        ORCHESTRATOR_RUN_SUBAGENTS,
        "true",
        Kind::Bool,
        "Workers use subagents",
        "A mission run asks its Claude worker to explore the code and to review its own changes through subagents, which keeps its own context for the work. Subagents never edit in parallel: they share the checkout. Also for runs you start yourself, with the mission loop off.",
    )
    .tags(&[Tag::Experimental]),
    Spec::new(
        ORCHESTRATOR_BUILD_CACHE,
        "false",
        Kind::Bool,
        "Workers share a build cache",
        "A mission run's session compiles Rust through sccache when its host has it, so a fresh checkout's build reuses what earlier runs compiled. A host without sccache runs as before. Also for runs you start yourself, with the mission loop off.",
    )
    .tags(&[Tag::Experimental]),
    Spec::new(
        ORCHESTRATOR_PLANNER_READS,
        "false",
        Kind::Bool,
        "Planner reads the repository",
        "The mission planner may read the mission's repository (read, search and list files in its checkout, nothing else) before it breaks a goal into tasks, so it can split the work along the files it touches. Planning takes longer and costs more.",
    )
    .tags(&[Tag::Experimental]),
    Spec::new(
        CONTROL_AUTO_CONTINUE,
        "true",
        Kind::Bool,
        "Go on with the recommended option",
        "Only at Within your brief or Autopilot: Control's chat sends the option its agent marked recommended once nobody has answered for the minutes below, once, even with the app closed. Typing or Cancel stops it. Never for a push, a delete or another step hard to undo.",
    ),
    Spec::new(
        CONTROL_AUTO_CONTINUE_MINUTES,
        "10",
        Kind::Int { min: 1, max: 1440 },
        "Wait before going on",
        "How long Control's chat waits for your answer before it sends the recommended option.",
    )
    .unit(Unit::Minutes),
    Spec::new(
        CONTROL_REACT_TO_EVENTS,
        "true",
        Kind::Bool,
        "Tell Control what changed",
        "Control's agent gets a short note when a session it started finishes, gets stuck, fails or is lost, when a mission it handed off waits on you, or when a host goes down or runs low. Only while it is idle, and never while automation is paused.",
    ),
    Spec::new(
        CONTROL_FEED_MIN_INTERVAL_SECS,
        "900",
        Kind::Secs,
        "Time between notes to Control",
        "The shortest time between two notes to Control's agent. A note goes only when something needs Control (a question, a failure, failing checks, a lost session, a host down); finished turns wait and go out with the next one.",
    )
    .unit(Unit::Seconds)
    .zero("no wait")
    .tags(&[Tag::Advanced]),
    Spec::new(
        CONTROL_SWITCH_AT_LIMIT,
        "true",
        Kind::Bool,
        "Move Control off a spent login",
        "When Control's account hits its limit or its login is signed out, resume Control's conversation under another signed-in login with headroom: on its host first, then on another host. Not while Control runs on a login you chose for it (Login in Control's header).",
    ),
    Spec::new(
        CONTROL_SWEEP,
        "true",
        Kind::Bool,
        "Control sweeps what it handed out",
        "The note to Control's agent also names a pull request it handed out that has merge conflicts or failing checks, and a mission it handed off that made no progress for a while, once per change. Within your brief it fixes or reassigns them, asking as usual; at Ask first it only tells you.",
    ),
    Spec::new(
        CONTROL_SESSION_CARE,
        "true",
        Kind::Bool,
        "Control looks after its sessions",
        "Within your brief, Control restarts a stuck session it started itself without asking, also under another login after a limit. At Autopilot it also retires one whose work is done, after committing and pushing it. Off, or at Ask first: both wait for you.",
    ),
    Spec::new(
        CONTROL_FOLLOW_QUIET_HOURS,
        "24",
        Kind::Int { min: 1, max: 720 },
        "Stop following after",
        "Control stops following a session it started or briefed once it is done, killed or its pull request merged, or after this long without a turn. Briefing it again follows it again. Past it, at Within your brief a prompt Control sends there asks you first.",
    )
    .unit(Unit::Hours)
    .tags(&[Tag::Advanced]),
    Spec::new(
        CONTROL_JOURNAL,
        "true",
        Kind::Bool,
        "Brief Control from its journal",
        "When Control starts a new conversation (a restart, a move to another host, a compaction or a new chat), fleet first tells it what it was following, what it asked you and what you last said.",
    ),
    Spec::new(
        PLAYBOOK_PRESS_ENTER,
        "false",
        Kind::Bool,
        "Press Enter when stuck",
        "Press Enter for sessions stuck on a \"Press Enter\" prompt. Auth menus, trust prompts and reconnects are always notify-only.",
    ),
    Spec::new(
        PLAYBOOK_OOM_RECREATE,
        "false",
        Kind::Bool,
        "Recreate out-of-memory sessions",
        "Recreate a session that ran out of memory, within the budget below.",
    ),
    Spec::new(
        PLAYBOOK_OOM_MAX_ATTEMPTS,
        "2",
        Kind::Int { min: 0, max: 20 },
        "Out-of-memory budget",
        "Recreates one session may get per 24 hours. A session that is working, or finished a turn after the flag, is never recreated.",
    )
    .unit(Unit::Count)
    .zero("never"),
    Spec::new(
        AUTOFIX_AUTO_SAFE,
        "true",
        Kind::Bool,
        "Apply safe fixes automatically",
        "Apply fixes marked safe without asking, then tell you: refreshing fleet's files on a host, and re-adding or repairing fleet's entry in a host's ~/.claude.json (written with that host's own fleet token). Replacing a token, signing in and typing into sessions always wait for you.",
    ),
    Spec::new(
        AUTOFIX_MAX_ATTEMPTS,
        "3",
        Kind::Int { min: 0, max: 10 },
        "Automatic fix attempts",
        "How many times fleet tries to fix one problem by itself in 24 hours (a problem that keeps coming back counts as one) before it waits for you.",
    )
    .unit(Unit::Count)
    .zero("never"),
    Spec::new(
        AUTOFIX_DETECTOR_OPERATOR,
        "true",
        Kind::Bool,
        "Check Control's access",
        "Notice when Control's token belongs to nobody, which leaves it unable to see any session.",
    ),
    Spec::new(
        AUTOFIX_DETECTOR_HOST,
        "true",
        Kind::Bool,
        "Check hosts",
        "Notice hosts with out-of-date fleet files, silent hooks, or an old agent or Claude Code, and hosts fleet cannot reach: it says why (the agent, DNS, a timeout, SSH, a VPN that looks down) and restarts a disconnected agent over SSH.",
    ),
    Spec::new(
        AUTOFIX_DETECTOR_MCP_ENTRY,
        "true",
        Kind::Bool,
        "Check each host's fleet connection",
        "Every 10 minutes, read the fleet entry in each host's ~/.claude.json (its token is hashed on the host and never sent) and notice one that is missing, points elsewhere or carries the wrong token.",
    ),
    Spec::new(
        AUTOFIX_DETECTOR_STUCK,
        "true",
        Kind::Bool,
        "Check stuck sessions",
        "Notice sessions stuck on a reconnect, a trust or sign-in prompt, a Press Enter wait or out of memory, and offer the fix. A session at the sign-in menu is resumed under another signed-in login of its own account on that host.",
    ),
    Spec::new(
        RECOVERY_AUTO_RESTORE,
        "true",
        Kind::Bool,
        "Bring killed sessions back",
        "Resume a session when its host killed the process (out of memory), its tmux server stopped or the host rebooted, noted on its timeline. Control is restarted, or moved to another host once its own has been silent for five minutes, and told.",
    ),
    Spec::new(
        RECOVERY_GRACE_SECS,
        "60",
        Kind::Secs,
        "Wait before bringing back",
        "How long after a session is lost before it is brought back, so a reboot is recognised as one and the memory that ran out can settle.",
    )
    .unit(Unit::Seconds)
    .zero("at once")
    .tags(&[Tag::Advanced]),
    Spec::new(
        RECOVERY_MAX_ATTEMPTS,
        "2",
        Kind::Int { min: 0, max: 20 },
        "Automatic restore budget",
        "Automatic restores one session may get per 24 hours, failed ones included. Past it fleet stops; if this loss's own restores failed that often, it waits for a person.",
    )
    .unit(Unit::Count)
    .zero("never"),
    Spec::new(
        RECOVERY_MAX_MEM_PRESSURE,
        "20",
        Kind::Int { min: 1, max: 100 },
        "Restore under memory pressure below",
        "Memory pressure on a host at or over which killed sessions wait to be brought back. The host's out-of-memory killer acts at 50 by default; restoring near it only feeds the next kill.",
    )
    .unit(Unit::Percent)
    .tags(&[Tag::Advanced]),
    Spec::new(
        AGENTS_POLL_INTERVAL_SECS,
        "300",
        Kind::Secs,
        "Agents poll interval",
        "Seconds between two looks of one agent rule at what it watches (a repo's pull requests, a Jira project). An agent works only under a rule a person granted.",
    )
    .unit(Unit::Seconds)
    .zero("off"),
    Spec::new(
        AGENTS_MAX_CONCURRENT,
        "3",
        Kind::Int { min: 1, max: 10 },
        "Agents running at once",
        "Agent jobs that run at the same time, every agent together. A pull request or a ticket never has two at once.",
    )
    .unit(Unit::Count),
    Spec::new(
        AGENTS_MAX_RETRIES,
        "3",
        Kind::Int { min: 1, max: 10 },
        "Agent job attempts",
        "Runs one agent job may get. A failure worth retrying waits 1, 2, 4 … minutes; one that would fail the same way again ends the job at once.",
    )
    .unit(Unit::Count),
    Spec::new(
        GC_ENABLED,
        "false",
        Kind::Bool,
        "Garbage-collect idle sessions",
        "Stop or remove sessions that have been idle longer than the limits below.",
    )
    .danger("Idle sessions past the limits below will be stopped or removed without asking."),
    Spec::new(
        GC_BG_IDLE_SECS,
        "86400",
        Kind::Secs,
        "Background agent idle limit",
        "How long a background agent may sit idle before it is stopped.",
    )
    .unit(Unit::Hours)
    .zero("never"),
    Spec::new(
        GC_SHELL_IDLE_SECS,
        "604800",
        Kind::Secs,
        "Shell idle limit",
        "How long a shell session may sit inactive before it is killed.",
    )
    .unit(Unit::Hours)
    .zero("never"),
    Spec::new(
        GC_WORK_IDLE_SECS,
        "0",
        Kind::Secs,
        "Work session idle limit",
        "How long a work session may sit idle before it is removed. A dirty worktree goes through safe remove.",
    )
    .unit(Unit::Hours)
    .zero("never"),
    Spec::new(
        GC_SWEEP_INTERVAL_SECS,
        "300",
        Kind::Secs,
        "GC sweep interval",
        "Seconds between garbage-collection sweeps. 0 = off: no retention deletes, idle killing or auto-tidy at all.",
    )
    .unit(Unit::Seconds)
    .zero("off")
    .tags(&[Tag::Advanced]),
    Spec::new(
        GC_EXTERNAL_LOST_TTL_SECS,
        "3600",
        Kind::Secs,
        "Keep lost outside sessions",
        "How long a lost session from outside fleet is kept before it is removed. It can never be resumed; this only rides out a restart.",
    )
    .unit(Unit::Hours)
    .zero("the next pass")
    .tags(&[Tag::Advanced]),
    Spec::new(
        PROJECTS_BASE_PATH,
        "{}",
        Kind::PathMap,
        "Projects roots",
        "Per-host folder that holds your repositories. The local host with no entry uses $CLAUDE_FLEET_PROJECTS_BASE when set; every other host the layout default.",
    ),
    Spec::new(
        PROJECTS_LAYOUT,
        "github",
        Kind::Choice(LAYOUTS),
        "Projects layout",
        "Where a repository sits under the projects root: github puts it at root/owner/repo, flat at root/repo.",
    )
    .labels(&[("github", "github: root/owner/repo"), ("flat", "flat: root/repo")]),
    Spec::new(
        TASKS_MAX_AGE_SECS,
        "86400",
        Kind::Secs,
        "Task timeout",
        "How long an open task (counted from its start, else its creation) may run before the liveness sweep fails it.",
    )
    .unit(Unit::Hours)
    .zero("never"),
    Spec::new(
        REPAIR_AUTO_ON_TICK,
        "false",
        Kind::Bool,
        "Re-create vanished worktrees",
        "Re-add deleted worktree directories without anyone opening them. A stale entry is dropped only when its parent folder is the one seen while it was healthy, so an unmounted volume is never touched.",
    ),
    Spec::new(
        REPAIR_TICK_INTERVAL_SECS,
        "600",
        Kind::SecsMin(REPAIR_TICK_MIN_SECS),
        "Workspace check interval",
        "Seconds between automatic workspace checks, each repairing at most five worktrees.",
    )
    .unit(Unit::Seconds)
    .tags(&[Tag::Advanced]),
    Spec::new(
        DOWNLOADS_MAX_FILE_MB,
        "100",
        Kind::Int { min: 1, max: 4096 },
        "Downloads: largest file",
        "Largest file a session can send to your devices; a bigger one is refused.",
    )
    .unit(Unit::Mib),
    Spec::new(
        DOWNLOADS_MAX_TOTAL_MB,
        "2048",
        Kind::Int {
            min: 1,
            max: 1_048_576,
        },
        "Downloads: total space",
        "How much the kept downloads may take together. A new file pushes out the oldest ones.",
    )
    .unit(Unit::Mib),
    Spec::new(
        DOWNLOADS_KEEP_SECS,
        "604800",
        Kind::Secs,
        "Keep downloads",
        "How long a sent file is kept for your devices before it is removed.",
    )
    .unit(Unit::Days)
    .zero("until removed"),
    Spec::new(
        VOICE_ENABLED,
        "false",
        Kind::Bool,
        "Voice relay",
        "Let Claude Code's /voice on a host record from the microphone of the app attached to it. The microphone opens only while you record, for a session you turned 🎤 on for.",
    ),
    Spec::new(
        VOICE_MAX_CAPTURE_SECS,
        "300",
        Kind::Secs,
        "Voice: longest recording",
        "A recording longer than this is cut off.",
    )
    .unit(Unit::Seconds)
    .zero("no limit"),
    Spec::new(
        VOICE_CLAIM_TTL_SECS,
        "1800",
        Kind::Secs,
        "Voice: microphone idle release",
        "A session's 🎤 turns itself off after this long without a recording.",
    )
    .unit(Unit::Seconds)
    .zero("never"),
    Spec::new(
        MOVE_MAX_TRANSCRIPT_MB,
        "200",
        Kind::Int {
            min: 1,
            max: MOVE_MAX_TRANSCRIPT_MB_MAX,
        },
        "Move: transcript cap",
        "Largest transcript Move to host copies; a bigger one is refused.",
    )
    .unit(Unit::Mib)
    .tags(&[Tag::Advanced]),
    Spec::new(
        MOVE_MAX_BUNDLE_MB,
        "500",
        Kind::Int {
            min: 1,
            max: MOVE_MAX_BUNDLE_MB_MAX,
        },
        "Move: git bundle cap",
        "Largest git bundle of unpushed work Move to host relays; a bigger one is refused.",
    )
    .unit(Unit::Mib)
    .tags(&[Tag::Advanced]),
    Spec::new(
        MOVE_IGNORED_ENTRY_KB,
        "1024",
        Kind::Int {
            min: 1,
            max: MOVE_IGNORED_ENTRY_KB_MAX,
        },
        "Move: ignored entry cap",
        "Largest single git-ignored file or directory Move to host carries; bigger ones are left behind.",
    )
    .unit(Unit::Kib)
    .tags(&[Tag::Advanced]),
    Spec::new(
        MOVE_IGNORED_TOTAL_MB,
        "20",
        Kind::Int {
            min: 1,
            max: MOVE_IGNORED_TOTAL_MB_MAX,
        },
        "Move: ignored total cap",
        "Total git-ignored payload Move to host carries.",
    )
    .unit(Unit::Mib)
    .tags(&[Tag::Advanced]),
    Spec::new(
        MOVE_MAX_SESSION_STATE_MB,
        "200",
        Kind::Int {
            min: 1,
            max: MOVE_MAX_SESSION_STATE_MB_MAX,
        },
        "Move: session state cap",
        "Largest per-session Claude directory (subagent transcripts, tool results) Move to host carries; above it the biggest files stay behind.",
    )
    .unit(Unit::Mib)
    .tags(&[Tag::Advanced]),
    Spec::new(
        MOVE_WAIT_MAX_MINS,
        "240",
        Kind::Int {
            min: 1,
            max: MOVE_WAIT_MAX_MINS_MAX,
        },
        "Move: wait timeout",
        "How long \"Transfer when it finishes\" waits for the session to go idle before giving up.",
    )
    .unit(Unit::Minutes),
    Spec::new(
        USAGE_ENABLED,
        "true",
        Kind::Bool,
        "Collect token usage",
        "Sum each session's token usage from its Claude transcript and show an estimated cost. The daily spend limits and the mission, routine and organisation budgets count this spend: while it is off, they do not move.",
    ),
    Spec::new(
        SEARCH_INDEX_TRANSCRIPTS,
        "false",
        Kind::Bool,
        "Search conversation text",
        "Copy what is said in each session into the hub's search index, so a search finds it in any conversation. Turning it off deletes the copied text.",
    )
    .danger("Conversation text, which may hold secrets, will be stored in the hub's database.")
    .tags(&[Tag::Experimental]),
    Spec::new(
        SEARCH_TRANSCRIPT_DAYS,
        "30",
        Kind::Int { min: 1, max: 365 },
        "Conversation text kept",
        "Days of conversation text the search index keeps.",
    )
    .unit(Unit::Days)
    .tags(&[Tag::Advanced]),
    Spec::new(
        USAGE_INTERVAL_SECS,
        "300",
        Kind::Secs,
        "Usage interval",
        "Seconds between usage passes, one batched read per host. Off, spend limits and budgets do not move.",
    )
    .unit(Unit::Seconds)
    .zero("off")
    .tags(&[Tag::Advanced]),
    Spec::new(
        ACCOUNTS_PAUSE_AT,
        "90",
        Kind::Int { min: 50, max: 100 },
        "Ask before starting at",
        "Used share of an account's 5-hour or weekly window at which starting a session on it asks first and offers the login with the most headroom.",
    )
    .unit(Unit::Percent),
    Spec::new(
        ACCOUNTS_AUTO_SWITCH,
        "false",
        Kind::Bool,
        "Switch accounts automatically",
        "When a session's account runs out, resume it under the login on its host with the most headroom without asking. Each person can still turn it off for their own sessions on the Accounts page.",
    ),
    Spec::new(
        ACCOUNTS_AUTO_SWITCH_EARLY,
        "false",
        Kind::Bool,
        "Switch before the limit",
        "Also move an idle session once its account passes \"Ask before starting at\", so its next turn does not stall at the limit. A working session is never moved.",
    ),
    Spec::new(
        USAGE_PRICES_JSON,
        "{}",
        Kind::PriceMap,
        "Price overrides",
        "Per-model prices for the estimated cost, in USD per million tokens (input, output, cache_write, cache_read). {} uses the built-in prices only.",
    )
    .tags(&[Tag::Advanced]),
    Spec::new(
        REPORTS_MAX_ROWS,
        "5000",
        Kind::Int {
            min: 100,
            max: 100_000,
        },
        "Error reports kept",
        "Newest error and warning reports kept; older ones are pruned on every insert.",
    )
    .unit(Unit::Count)
    .tags(&[Tag::Advanced]),
    Spec::new(
        REPORTS_MAX_AGE_SECS,
        "604800",
        Kind::Secs,
        "Error report age",
        "How long an error or warning report is kept before the age sweep deletes it.",
    )
    .unit(Unit::Hours)
    .zero("never")
    .tags(&[Tag::Advanced]),
    Spec::new(
        HEALTH_CONTEXT_RED_PCT,
        "85",
        Kind::Int { min: 1, max: 100 },
        "Context red threshold",
        "Percent of the context window at which a session needs you. The chip turns red here and amber 15 points below.",
    )
    .unit(Unit::Percent),
    Spec::new(
        HEALTH_VERSION_MAX_AGE_SECS,
        "86400",
        Kind::SecsMin(crate::service::sessions::VERSIONS_REFRESH_SECS as u64 + 3600),
        "Trust a host's Claude version for",
        "How old a host's recorded Claude version may be before the \"older than the fleet\" badge stops trusting it and shows nothing. The hub re-reads versions every 6 hours, so at least 7 hours.",
    )
    .unit(Unit::Hours)
    .tags(&[Tag::Advanced]),
    Spec::new(
        HEALTH_DISK_LOW_PCT,
        "90",
        Kind::Int { min: 50, max: 100 },
        "Disk low at",
        "Used share of a host's home filesystem at which the host reads as disk low.",
    )
    .unit(Unit::Percent),
    Spec::new(
        HEALTH_MEM_LOW_PCT,
        "10",
        Kind::Int { min: 1, max: 50 },
        "Memory low at",
        "Available share of a host's memory at or under which the host reads as memory low. Sessions killed there are brought back only once it recovers.",
    )
    .unit(Unit::Percent),
    Spec::new(
        HEALTH_CPU_BUSY_PCT,
        "90",
        Kind::Int { min: 50, max: 100 },
        "CPU busy at",
        "Busy share of a host's CPUs at which the host reads as saturated, when two samples in a row reach it. Sessions killed there wait to be brought back until it calms down.",
    )
    .unit(Unit::Percent)
    .tags(&[Tag::Advanced]),
    Spec::new(
        HEALTH_CLAUDE_MAX_BEHIND,
        "30",
        Kind::Int { min: 0, max: 1000 },
        "Claude behind after",
        "Patch releases a host's Claude may trail the fleet's newest before the host reads as behind.",
    )
    .unit(Unit::Count)
    .tags(&[Tag::Advanced]),
    Spec::new(
        HEALTH_HOOKS_SILENT_SECS,
        "3600",
        Kind::SecsMin(300),
        "Hooks silent after",
        "How long a reachable host with a working session (or a turn in that time) may send no hook before it reads as hooks silent. Idle and failed sessions call no hooks, so they do not count.",
    )
    .unit(Unit::Minutes)
    .tags(&[Tag::Advanced]),
    Spec::new(
        PROVISION_FORCE_GIT_TREE,
        "false",
        Kind::Bool,
        "Provision into git-tracked skills",
        "Write fleet's skills even when a git work tree on the host, such as a dotfiles checkout, tracks files in fleet's two skill dirs. Off: provisioning refuses such a host; untracking or ignoring those two dirs is enough.",
    )
    .danger("Fleet will write its skills into a folder another git repository tracks.")
    .tags(&[Tag::Advanced]),
    Spec::new(
        PROVISION_INSTALL_AG,
        "true",
        Kind::Bool,
        "Install the ag launcher",
        "Provisioning installs fleet's ag launcher (~/.local/share/ag) and, when the host has no cl command, a cl shim (claude --yolo) in ~/.local/bin; panes use it when the host has no cl of its own. Off: provisioning leaves ag alone.",
    )
    .tags(&[Tag::Advanced]),
    Spec::new(
        WORK_RETENTION_JOURNAL_DAYS,
        "365",
        Kind::Int { min: 0, max: 3650 },
        "Retention: work journal",
        "Days a work journal row is kept once its conversation ended and its work is done or unlinked.",
    )
    .unit(Unit::Days)
    .zero("forever"),
    Spec::new(
        WORK_RETENTION_TRACKER_ITEMS_DAYS,
        "180",
        Kind::Int { min: 0, max: 3650 },
        "Retention: done tickets",
        "Days a done ticket that no session links to is kept in the cache.",
    )
    .unit(Unit::Days)
    .zero("forever"),
    Spec::new(
        WORK_RETENTION_TIMELINE_WORK_EVENTS_DAYS,
        "180",
        Kind::Int { min: 0, max: 3650 },
        "Retention: work timeline",
        "Days handover, nudge, tidy and withdrawn-suggestion timeline events are kept; the newest of each kind per session always stays.",
    )
    .unit(Unit::Days)
    .zero("forever"),
    Spec::new(
        WORK_RECENT_DAYS,
        "14",
        Kind::Int { min: 1, max: 365 },
        "Recent work",
        "How long ended work with no live session keeps a sidebar group.",
    )
    .unit(Unit::Days),
    Spec::new(
        WORK_SYNC_INTERVAL_SECS,
        "300",
        Kind::Secs,
        "Tracker sync interval",
        "Seconds between tracker sync passes. Under a minute is raised to one.",
    )
    .unit(Unit::Seconds)
    .zero("off")
    .restart(Restart::App),
    Spec::new(
        CATALOG_SCAN_CHECK_SECS,
        "3600",
        Kind::Secs,
        "Asset scan check",
        "How often fleet looks for hosts whose asset scan is stale, and rescans them. Under five minutes is raised to five.",
    )
    .unit(Unit::Minutes)
    .zero("off")
    .restart(Restart::App),
    Spec::new(
        CATALOG_SCAN_MAX_AGE_SECS,
        "86400",
        Kind::Secs,
        "Asset scan age",
        "A host's assets are rescanned once its last scan is older than this, and every host after the catalog or a sync changes.",
    )
    .unit(Unit::Hours)
    .tags(&[Tag::Advanced]),
    Spec::new(
        CATALOG_AUTO,
        "true",
        Kind::Bool,
        "Asset cards and safe sync",
        "After each asset scan, hide fleet's own and Claude's internal assets, propose changeset cards, and, for layers already rolled out once, install what a host is missing and adopt identical copies. Never changes, overwrites or removes a copy a host already has.",
    ),
    Spec::new(
        CATALOG_AUTO_PUSH,
        "false",
        Kind::Bool,
        "Push applied cards",
        "Push the catalog repo right after a changeset card commits to it or is undone. Off: push it yourself.",
    ),
    Spec::new(
        WORK_DESCRIBE_CACHE_SECS,
        "300",
        Kind::Secs,
        "Ticket description cache",
        "How long a fetched ticket description is reused before the tracker is asked again; never longer than the done-tickets retention window.",
    )
    .unit(Unit::Minutes)
    .zero("off")
    .tags(&[Tag::Advanced]),
    Spec::new(
        WORK_TRUSTED_BRANCH_PROJECTS,
        "[]",
        Kind::IdSet,
        "Trusted branch projects",
        "Projects where a sole ticket key in the branch name links automatically; elsewhere it is a suggestion. Set from the work popover.",
    ),
    Spec::new(
        WORK_EVIDENCE_SNIPPETS,
        "true",
        Kind::Bool,
        "Keep evidence snippets",
        "Keep a short, redacted prompt snippet around a detected ticket key as evidence. Off keeps only the matched text.",
    ),
    Spec::new(
        WORK_SESSION_START_CONTEXT,
        "false",
        Kind::Bool,
        "Ticket context at session start",
        "Give Claude the linked ticket at session start. Makes the start hook synchronous, which can add up to 2 s when the hub is down.",
    )
    .restart(Restart::Hooks)
    .tags(&[Tag::Experimental]),
    Spec::new(
        WORK_CLASSIFY_NUDGE,
        "false",
        Kind::Bool,
        "Classification nudge",
        "After three prompts with no ticket, ask Claude once which of your few open tickets it is on. Its answer is only ever a suggestion.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .per_org(),
    Spec::new(
        WORK_MEMBERS_PLAN_SPRINTS,
        "false",
        Kind::Bool,
        "Members plan sprints",
        "Let an organisation's members, not only its admins, create and change its sprints and releases. Viewers never can; anyone can keep personal ones.",
    )
    .per_org(),
    Spec::new(
        WORK_SUMMARY_MODEL,
        "haiku",
        Kind::Choice(SUMMARY_MODELS),
        "Summary model",
        "The model Summarise runs on for a past session, on that session's own host and account.",
    )
    .tags(&[Tag::Ai])
    .per_org(),
    Spec::new(
        WORK_CONTEXT_HELP,
        "false",
        Kind::Bool,
        "Context help",
        "Terminal and composer: Ask asks a model about the line you are typing, with its history as context, on the session's host. A proposed command is put on the line, never run.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_HELP_MODEL,
        "haiku",
        Kind::Choice(SUMMARY_MODELS),
        "Writing help model",
        "The model that answers a question asked at a terminal or composer prompt line, and that tunes a prompt, on the session's own host and account.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_PROMPT_TUNE,
        "false",
        Kind::Bool,
        "Prompt tuner",
        "Composer and routine prompt: Tune has a model rewrite your draft into a clearer prompt for the agent, on the session's or routine's host. It runs on the Writing help model. You see the rewrite beside your draft and accept, edit or discard it; nothing is sent.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_DRAFT_COMMIT_MESSAGES,
        "false",
        Kind::Bool,
        "Draft commit messages",
        "Files tab: Draft writes a commit message from the staged diff with claude -p on the session's host. A draft is text you edit and commit yourself.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_DRAFT_BRIEFS,
        "false",
        Kind::Bool,
        "Draft agent briefs",
        "Starting from a ticket: Draft writes the agent's brief from the ticket before the first prompt, on the planned host.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_DRAFT_TASK_TITLES,
        "false",
        Kind::Bool,
        "Draft task titles",
        "New task: once you have written the notes, the title is drafted from them with claude -p on this machine, or on the first reachable host when it is not a fleet host. A draft is text you edit before you create the task.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_DRAFT_RELEASE_NOTES,
        "false",
        Kind::Bool,
        "Draft release notes",
        "Missions: Draft writes a finished mission's release note from its merged PRs, and a stuck mission's triage card, on the mission's planner host.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_DRAFT_MORNING_BRIEF,
        "false",
        Kind::Bool,
        "Draft the morning brief",
        "Today: Draft the brief writes the morning brief from today's digest with claude -p on the host of one of today's sessions.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_DASHBOARD_SUMMARY,
        "false",
        Kind::Bool,
        "Dashboard summaries",
        "Dashboards: a summary widget writes its paragraph from the page's counts with claude -p on the host of one of your sessions running today.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_CATCH_UP_SUMMARIES,
        "false",
        Kind::Bool,
        "Catch-up summaries",
        "A watched session offers \"Since 13:20\": what it did since you last looked, summarised on its own host and account. It needs no organisation's consent to Jev: only the summary check (decide.jev.summary_check) sends the excerpt there.",
    )
    .tags(&[Tag::Ai]),
    Spec::new(
        WORK_ATTACHMENT_MAX_MB,
        "10",
        Kind::Int {
            min: 1,
            max: crate::store::ATTACHMENT_MAX_MB_CEILING,
        },
        "Largest attachment",
        "The largest file or image a task takes. At most 16 MiB: what one call between the desktop and the hub carries.",
    )
    .unit(Unit::Mib),
    Spec::new(
        WORK_TIDY_DONE_DAYS,
        "2",
        Kind::Int { min: 1, max: 365 },
        "Tidy: done for",
        "Days a linked ticket must be done before Tidy up suggests its session.",
    )
    .unit(Unit::Days),
    Spec::new(
        WORK_TIDY_IDLE_HOURS,
        "4",
        Kind::Int { min: 1, max: 720 },
        "Tidy: idle for",
        "Hours a session must be idle before any tidy reason suggests it.",
    )
    .unit(Unit::Hours),
    Spec::new(
        WORK_TIDY_IDLE_UNLINKED_DAYS,
        "7",
        Kind::Int { min: 1, max: 90 },
        "Tidy: unlinked for",
        "Days a session with no work linked must sit idle and unprompted before Tidy up suggests it. Only ever suggested, never auto-tidied.",
    )
    .unit(Unit::Days)
    .per_org(),
    Spec::new(
        WORK_AUTO_TIDY,
        "false",
        Kind::Bool,
        "Auto-tidy",
        "Let the GC sweep act on the allowed tidy reasons by itself, by safe kill or archive only. Off, Tidy up only suggests. An organisation can override it.",
    )
    .danger("The sweep will safe-kill finished sessions without asking."),
    Spec::new(
        WORK_AUTO_TIDY_REASONS,
        "done_idle,pr_merged_idle",
        Kind::ChoiceSet(AUTO_TIDY_REASONS),
        "Auto-tidy reasons",
        "The tidy reasons auto-tidy may act on.",
    )
    .labels(&[("done_idle", "Done and idle"), ("pr_merged_idle", "PR merged, idle"), ("not_planned", "Won't do / duplicate")]),
    Spec::new(
        UPDATE_TRACK,
        "stable",
        Kind::Choice(UPDATE_TRACKS),
        "Release track",
        "Which releases the hub follows for its fleet: stable, beta (release candidates too), nightly (main, at most every two hours) or dev (every green push to main).",
    ),
    Spec::new(
        UPDATE_HUB_MODE,
        "notify",
        Kind::Choice(UPDATE_MODES),
        "Hub updates",
        "manual: only a pinned version; notify: offer the update; automatic: install it at the next quiet point.",
    ),
    Spec::new(
        UPDATE_AGENT_MODE,
        "automatic",
        Kind::Choice(UPDATE_MODES),
        "Agent updates",
        "The same choice for fleet-agent on hosts the hub cannot reach.",
    ),
    Spec::new(
        UPDATE_DESKTOP_MODE,
        "notify",
        Kind::Choice(UPDATE_MODES),
        "Desktop updates",
        "The same choice for the desktop app.",
    ),
    Spec::new(
        UPDATE_MOBILE_MODE,
        "notify",
        Kind::Choice(UPDATE_MOBILE_MODES),
        "Phone updates",
        "manual or notify: a phone never installs an update silently.",
    ),
    Spec::new(
        UPDATE_CHECK_INTERVAL_SECS,
        "21600",
        Kind::SecsMin(UPDATE_CHECK_INTERVAL_MIN_SECS),
        "Update check interval",
        "How often the hub re-reads the release channel, and clients check again. Desktops check at most hourly and at least daily.",
    )
    .unit(Unit::Hours),
    Spec::new(
        UPDATE_WINDOW,
        "",
        Kind::TimeRange,
        "Maintenance window",
        "A daily range in UTC, like 02:00-05:00, in which automatic updates install. Outside it they wait; an offer to a person is not held. Empty: any time.",
    ),
    Spec::new(
        UPDATE_ROLLOUT_WAVE_SECS,
        "3600",
        Kind::SecsMin(UPDATE_ROLLOUT_WAVE_MIN_SECS),
        "Rollout wave soak",
        "How long each wave of a staged rollout runs before the next opens, if its failure ratio stays under the rollout's halt ratio.",
    )
    .unit(Unit::Minutes),
    Spec::new(
        UPDATE_MIRROR,
        "false",
        Kind::Bool,
        "Mirror release files",
        "Serve the agent and hub tarballs, desktop bundles and the phone's APK from this hub, for machines that cannot reach GitHub. Each file is fetched once and checked against the signed release.",
    ),
    Spec::new(
        DECIDE_JEV_ENABLED,
        "false",
        Kind::Bool,
        "Decisions (Jev)",
        "The kill switch for TypeSafe's decision model. Off, nothing is ever sent. On, data goes only for organisations that opted in, redacted.",
    )
    .tags(&[Tag::Experimental, Tag::Network, Tag::Ai])
    .danger("Redacted session and ticket data will be sent to TypeSafe for organisations that opted in."),
    Spec::new(
        DECIDE_JEV_STATUS_MAP,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: status map",
        "Proposing a status category for an Asana section. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_WORK_LINK,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: work link",
        "Choosing a ticket for a session no rule could link. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_START_PROJECT,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: start repository",
        "Pre-selecting the repository of a task's first start. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_SIBLING_REPOS,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: sibling repository",
        "Pre-ticking the other repository a ticket start also needs. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_HOST_PLACEMENT,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: session host",
        "Pre-selecting the host of a new session when no rule, limit or offline host decides. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_QUICK_ANSWER,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: quick answer",
        "Showing the likely option first in an agent's question or a chat form. Never on a push, a permission or a risky option. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_ADOPT_TARGET,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: adopt into",
        "Prefilling the project when you adopt a pane fleet did not start. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_RESTORE_TARGET,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: restore into",
        "Prefilling the project when you restore a conversation found on a host. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_DUPLICATE,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: duplicate task",
        "Flagging a proposed task that may duplicate an existing one. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_WORK_PLACEMENT,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: task group",
        "Proposing a Work-view group for a new task no rule or person placed. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_RELATED_SESSION,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: related session",
        "Noticing another of your sessions working on the same thing. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_CONTROL_ROUTE,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: Control routing",
        "Proposing which mission or session a message typed in Control is about. A short or unclear message gets a question instead. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_SUMMARY_CHECK,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: summary check",
        "Checking a watcher's summary of a session against its transcript. Shadow only records; assist hides a summary the transcript does not support.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: check first")]),
    Spec::new(
        DECIDE_JEV_TURN_OUTCOME,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: turn outcome",
        "Reading what a turn came to (finished, a question, stuck) from the end of the screen when hooks say nothing. Shadow only records; assist sets the Inbox state, and any hook overrides it. Sends reply text only for organisations that allow it.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: set the state")]),
    Spec::new(
        DECIDE_JEV_MISSION_TRIAGE,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: mission triage",
        "Proposing a stuck mission's outcome and next step. Never completes a mission or sets Verified. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_ROUTINE_RUN_OUTCOME,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: routine run outcome",
        "Reading whether a routine run did work, found nothing to do or needs you, from the end of its screen. Shadow only records; assist sets the outcome, so a run with nothing to do stays out of the Inbox. A failed exit or a rule wins. Sends reply text only for organisations that allow it.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: set the outcome")]),
    Spec::new(
        DECIDE_JEV_PR_TRIAGE,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: PR triage",
        "Guessing what a stuck pull request needs (a fix, a regenerate, a base merge, a re-run, or a person) when the PR shepherd finds it conflicting or red. Sends the PR's check names and states, no code. Shadow only records; assist is recorded the same way for now.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: record only")]),
    Spec::new(
        DECIDE_JEV_MAIN_TICKET,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: main ticket",
        "Proposing the main ticket in Review when a session's first prompt names several. A branch naming one decides without Jev. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_TRACKER_DUPLICATE,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: local task duplicates a ticket",
        "Flagging in Review a new local task that may be the same work as an open tracker ticket. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_RESUME_OR_NEW,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: resume or start fresh",
        "Proposing, in New session, whether to resume a past session of the same work or start fresh. A single recent past session decides without Jev. Shadow only records; assist suggests.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: suggest")]),
    Spec::new(
        DECIDE_JEV_LIMIT_SWITCH,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: login for an automatic switch",
        "Asking which login an out-of-credit session should resume under when it is switched automatically. The login with the most headroom is used either way; Jev's pick is recorded beside it so the two can be compared.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: record only for now")]),
    Spec::new(
        DECIDE_JEV_RESTORE_TIMING,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: when to bring a killed session back",
        "Asking whether a killed session due back on a loaded host, or one whose recovery failed, should resume now, wait or move. Off: wait while loaded. Assist follows the answer, never past the low-memory floor; a move is only noted.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: follow, within limits")]),
    Spec::new(
        DECIDE_JEV_STUCK_TRIAGE,
        "off",
        Kind::Choice(DECIDE_MODES),
        "Jev: how to get a stuck screen moving",
        "When Jev's turn outcome (in Assist) reads a screen as stuck that no rule knows, ask what gets it moving. Sends the screen's end, so reply-text consent is needed too. Assist offers a restart on its conversation for you to press; other answers are advice.",
    )
    .tags(&[Tag::Experimental, Tag::Ai])
    .labels(&[("off", "Off"), ("shadow", "Shadow: record only"), ("assist", "Assist: propose a fix")]),
    Spec::new(
        DECIDE_JEV_UNASSIGNED,
        "false",
        Kind::Bool,
        "Jev: send unassigned",
        "Also send sessions and tickets that belong to no organisation.",
    )
    .tags(&[Tag::Experimental, Tag::Network])
    .danger("Sessions and tickets outside every organisation will be sent to TypeSafe too."),
    Spec::new(
        DECIDE_JEV_UNASSIGNED_REPLY,
        "false",
        Kind::Bool,
        "Jev: send unassigned replies",
        // Every use case by name (review w12-1); what each one sends is in
        // the confirmation below, longer than a setting's help may be.
        "Also send Claude's own text from sessions in no organisation, on top of the sessions themselves, for whichever of the turn outcome, a routine run's outcome, the summary check, mission triage, the duplicate check, quick answer and stuck-screen triage is on. The confirmation says what each sends.",
    )
    .tags(&[Tag::Experimental, Tag::Network])
    .danger(concat!(
        "Claude's own text from sessions outside every organisation will be sent to TypeSafe too: ",
        crate::service::decide::reply_text_uses!(),
        "."
    )),
    Spec::new(
        DECIDE_JEV_TIMEOUT_MS,
        "1500",
        Kind::Int {
            min: 100,
            max: 30_000,
        },
        "Jev: timeout",
        "How long one call may take. A call is never retried.",
    )
    .unit(Unit::Ms)
    .tags(&[Tag::Advanced]),
    Spec::new(
        DECIDE_JEV_BREAKER_FAILURES,
        "5",
        Kind::Int { min: 1, max: 100 },
        "Jev: breaker failures",
        "Failed calls in a row that open the circuit breaker.",
    )
    .unit(Unit::Count)
    .tags(&[Tag::Advanced]),
    Spec::new(
        DECIDE_JEV_BREAKER_OPEN_SECS,
        "300",
        Kind::Int {
            min: 10,
            max: 86_400,
        },
        "Jev: breaker pause",
        "How long an open breaker refuses calls.",
    )
    .unit(Unit::Seconds)
    .tags(&[Tag::Advanced]),
    Spec::new(
        DECIDE_JEV_DAILY_TOKEN_BUDGET,
        "2000000",
        Kind::Int {
            min: 0,
            max: 1_000_000_000,
        },
        "Jev: daily token budget",
        "Input tokens the decision model may be sent per UTC day. At $0.042 per million, the default is under $0.09 a day.",
    )
    .unit(Unit::Tokens)
    .zero("no calls"),
    Spec::new(
        DECIDE_JEV_MODEL,
        "jev-1.13.0",
        Kind::Choice(DECIDE_JEV_MODELS),
        "Jev: model",
        "The model version a request names. jev-1.13.0 is pinned; jev-latest follows TypeSafe.",
    )
    .tags(&[Tag::Advanced]),
    Spec::new(
        DECIDE_HAIKU_SHADOW,
        "false",
        Kind::Bool,
        "Second opinion from Claude",
        "Also ask Claude every question a Jev use case in shadow or assist asks, on the host below, and record its answer beside Jev's to compare them. Nothing acts on it.",
    )
    .tags(&[Tag::Experimental, Tag::Network])
    .danger("Each question's redacted state goes over SSH to the host below and on to Anthropic through that host's Claude account."),
    Spec::new(
        DECIDE_HAIKU_HOST,
        "",
        Kind::Text { max: 64 },
        "Second opinion: host",
        "The host whose Claude account answers: the alias of a host in the fleet. Only questions about its own organisation are sent to it.",
    )
    .tags(&[Tag::Experimental]),
    Spec::new(
        DECIDE_HAIKU_MODEL,
        "haiku",
        Kind::Choice(SUMMARY_MODELS),
        "Second opinion: model",
        "The Claude model the second opinion asks.",
    )
    .tags(&[Tag::Experimental, Tag::Advanced]),
    Spec::new(
        DECIDE_HAIKU_DAILY_CALLS,
        "200",
        Kind::Int {
            min: 0,
            max: 10_000,
        },
        "Second opinion: calls a day",
        "Questions the second opinion may ask per UTC day. One at a time; a question that comes while one is running is not asked.",
    )
    .unit(Unit::Count)
    .tags(&[Tag::Experimental, Tag::Advanced])
    .zero("no calls"),
    Spec::new(
        DECIDE_RETENTION_DAYS,
        "90",
        Kind::Int { min: 0, max: 3650 },
        "Jev: keep runs",
        "Days a decision record (ids and numbers, never text) is kept.",
    )
    .unit(Unit::Days)
    .zero("forever"),
    Spec::new(
        AUDIT_RETENTION_DAYS,
        "365",
        Kind::Int { min: 0, max: 3650 },
        "Audit: keep admin events",
        "Days an administrative change (who changed which person, group, role or device) is kept.",
    )
    .unit(Unit::Days)
    .zero("forever"),
    Spec::new(
        DEVICE_TOKEN_TTL_DAYS,
        "90",
        Kind::Int { min: 0, max: 3650 },
        "Devices: sign out after idle days",
        "Days a paired device may go unused before it is signed out and must be paired again. Peer hubs and updaters are never signed out.",
    )
    .unit(Unit::Days)
    .zero("never"),
    Spec::new(
        DEVICE_TOKEN_MAX_AGE_DAYS,
        "0",
        Kind::Int { min: 0, max: 3650 },
        "Devices: sign out days after pairing",
        "Days after pairing a device is signed out, however often it is used. Peer hubs and updaters are never signed out.",
    )
    .unit(Unit::Days)
    .zero("off"),
    Spec::new(
        DECIDE_JEV_FLOORS,
        "",
        Kind::Text { max: 8192 },
        "Jev: fitted floors",
        "Confidence floors fitted from runs a person confirmed, corrected or rejected, written by fleet-hub decide floor fit --apply: not for editing by hand. A fitted floor only raises a feature's built-in one, for the question version and model it was fitted against.",
    )
    .tags(&[Tag::Advanced]),
    // ── read-only: owned and written elsewhere (D-P7) ──
    Spec::new(
        crate::service::hub::SETTING_BIND,
        "127.0.0.1",
        Kind::Text { max: 255 },
        "Hub bind address",
        "The address the hub daemon listens on. Loopback unless the daemon was started with a routable bind.",
    )
    .owned_by("fleet-hub serve --bind")
    .tags(&[Tag::Network]),
    Spec::new(
        crate::service::hub::SETTING_PUBLIC_URL,
        "",
        Kind::Text { max: 2048 },
        "Hub public URL",
        "The URL hosts and paired clients reach the hub at. Empty means loopback with a reverse tunnel per host.",
    )
    .owned_by("fleet-hub serve --public-url")
    .tags(&[Tag::Network]),
    Spec::new(
        crate::service::hub::SETTING_ALLOWED_HOSTS,
        "",
        Kind::Text { max: 4096 },
        "Hub allowed hosts",
        "Extra Host header values the hub accepts, comma-separated, besides the ones its bind and public URL imply.",
    )
    .owned_by("fleet-hub serve --allowed-host")
    .tags(&[Tag::Network, Tag::Advanced]),
    Spec::new(
        crate::service::hub::SETTING_LOCAL_HOST,
        "true",
        Kind::Bool,
        "Hub runs local sessions",
        "Whether the hub's own machine is a fleet host. On for the desktop; the daemon turns it off by default.",
    )
    .owned_by("fleet-hub serve --local-host"),
    Spec::new(
        crate::service::hub::SETTING_ALLOW_PLAINTEXT,
        "false",
        Kind::Bool,
        "Hub serves plaintext",
        "Whether the hub daemon may serve a routable bind without TLS.",
    )
    .owned_by("fleet-hub serve --allow-plaintext")
    .tags(&[Tag::Network]),
    Spec::new(
        crate::service::hub::SETTING_TLS,
        "off",
        Kind::Choice(HUB_TLS_MODES),
        "Hub TLS",
        "How the hub daemon terminates TLS: off, behind a proxy, or cert, with its own certificate.",
    )
    .owned_by("fleet-hub serve --tls")
    .tags(&[Tag::Network])
    .labels(&[("off", "Off (a proxy in front)"), ("cert", "Own certificate")]),
    Spec::new(
        crate::mcp::SETTING_ENABLED,
        "false",
        Kind::Bool,
        "Control API",
        "Whether the embedded control API (MCP) runs, so an AI assistant can drive the fleet.",
    )
    .owned_by("Settings → Control API")
    .tags(&[Tag::Ai]),
    Spec::new(
        crate::mcp::SETTING_PORT,
        "4180",
        Kind::Int {
            min: 1,
            max: 65_535,
        },
        "Control API port",
        "The localhost port the control API listens on.",
    )
    .unit(Unit::Count)
    .owned_by("Settings → Control API"),
    Spec::new(
        crate::mcp::guard::SETTING_CONFIRM_DESTRUCTIVE,
        "false",
        Kind::Bool,
        "Confirm destructive calls",
        "Every destructive control API call waits for a confirmation on the desktop.",
    )
    .owned_by("Settings → Control API"),
    Spec::new(
        crate::mcp::guard::SETTING_BROADCAST_INTERVAL,
        "30",
        Kind::Secs,
        "Broadcast interval",
        "Shortest time between two broadcast prompts from the same caller.",
    )
    .unit(Unit::Seconds)
    .owned_by("the settings table only")
    .tags(&[Tag::Advanced]),
    Spec::new(
        BUDGET_ORG_DAILY_USD,
        "0",
        Kind::Int {
            min: 0,
            max: 1_000_000,
        },
        "Org daily budget",
        "Estimated spend an org's sessions may reach in one UTC day before fleet warns. Each org can set its own. Fleet only warns; it never stops a session.",
    )
    .unit(Unit::Usd)
    .zero("no limit")
    .per_org(),
    Spec::new(
        BUDGET_ORG_MONTHLY_USD,
        "0",
        Kind::Int {
            min: 0,
            max: 10_000_000,
        },
        "Org monthly budget",
        "Estimated spend an org's sessions may reach in one calendar month (UTC) before fleet warns. Each org can set its own. Fleet only warns; it never stops a session.",
    )
    .unit(Unit::Usd)
    .zero("no limit")
    .per_org(),
    Spec::new(
        NOTIFY_DESKTOP,
        "needs_you,failed,blocked,routine_failed",
        Kind::ChoiceSet(NOTIFY_STATES),
        "Desktop",
        "The session states the desktop shows a notification for.",
    )
    .labels(NOTIFY_STATE_LABELS),
    Spec::new(
        NOTIFY_PHONE,
        // Blocked too: before the matrix a phone announced a stuck session,
        // a host down and an account at its limit, and still does unless
        // someone unticks it (Martin, 2026-10-09).
        "needs_you,failed,blocked,routine_failed",
        Kind::ChoiceSet(NOTIFY_STATES),
        "Phone",
        "The session states the phone shows a notification for.",
    )
    .labels(NOTIFY_STATE_LABELS),
    Spec::new(
        NOTIFY_SOUND,
        "needs_you",
        Kind::ChoiceSet(NOTIFY_STATES),
        "Sound",
        "The session states whose notification also plays a sound.",
    )
    .labels(NOTIFY_STATE_LABELS),
    Spec::new(
        NOTIFY_QUIET_HOURS,
        "",
        Kind::TimeRange,
        "Quiet hours",
        "A daily range, like 22:00-07:30, in which no notification is shown or sounded, on each device's own clock. Empty: none.",
    ),
    Spec::new(
        NOTIFY_QUIET_EXCEPT,
        "failed",
        Kind::ChoiceSet(NOTIFY_STATES),
        "Through quiet hours",
        "The states that still notify during quiet hours.",
    )
    .labels(NOTIFY_STATE_LABELS),
];

/// Parse + validate a `Kind::ChoiceSet` value into the chosen options, in
/// the set's order, without duplicates.
pub fn parse_choice_set(
    key: &str,
    options: &'static [&'static str],
    raw: &str,
) -> Result<Vec<&'static str>, IpcError> {
    let mut chosen = std::collections::BTreeSet::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let idx = options.iter().position(|o| *o == part).ok_or_else(|| {
            IpcError::new(
                codes::E_INVALID,
                format!(
                    "{key} takes a comma-separated subset of: {}",
                    options.join(", ")
                ),
            )
        })?;
        chosen.insert(idx);
    }
    Ok(chosen.into_iter().map(|i| options[i]).collect())
}

/// Most ids one `Kind::IdSet` holds.
pub const ID_SET_MAX: usize = 1000;

/// Parse + validate a `Kind::IdSet` value: a JSON array of positive
/// integers, at most [`ID_SET_MAX`].
pub fn parse_id_set(raw: &str) -> Result<std::collections::BTreeSet<i64>, IpcError> {
    let ids: Vec<i64> = serde_json::from_str(raw.trim()).map_err(|_| {
        IpcError::new(
            codes::E_INVALID,
            "must be a JSON array of positive integer ids",
        )
    })?;
    if ids.len() > ID_SET_MAX || ids.iter().any(|&i| i <= 0) {
        return Err(IpcError::new(
            codes::E_INVALID,
            format!("must hold at most {ID_SET_MAX} positive integer ids"),
        ));
    }
    Ok(ids.into_iter().collect())
}

/// Floor for `repair.tick_interval_secs`: `0` would repair on every pass.
pub const REPAIR_TICK_MIN_SECS: u64 = 60;

pub fn spec(key: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.key == key)
}

/// Validate one projects-root path: absolute or `~` / `~/…` (expanded
/// against the host's `$HOME`), no control characters, no `..` component.
/// The value ends up inside remote shell commands (always quoted) and in a
/// local `read_dir`, so traversal and control bytes are refused outright.
pub fn validate_base_path(label: &str, path: &str) -> Result<(), IpcError> {
    let bad = |msg: &str| Err(IpcError::new(codes::E_INVALID, format!("{label}: {msg}")));
    if path.is_empty() {
        return bad("path must not be empty");
    }
    if path.len() > MAX_PATH_LEN {
        return bad("path is too long");
    }
    if path.chars().any(char::is_control) {
        return bad("path must not contain control characters");
    }
    if !(path.starts_with('/') || path == "~" || path.starts_with("~/")) {
        return bad("path must be absolute or start with ~/");
    }
    if path.split('/').any(|c| c == "..") {
        return bad("path must not contain '..'");
    }
    Ok(())
}

/// Parse + validate a `Kind::PathMap` value into a map with trimmed paths.
pub fn parse_path_map(key: &str, raw: &str) -> Result<BTreeMap<String, String>, IpcError> {
    let map: BTreeMap<String, String> = serde_json::from_str(raw).map_err(|_| {
        IpcError::new(
            codes::E_INVALID,
            format!("{key} must be a JSON object of host alias to path strings"),
        )
    })?;
    let mut out = BTreeMap::new();
    for (alias, path) in map {
        // A map key, not a target: a `local` entry must not void the whole
        // map on a hub with `hub.local_host=false`.
        crate::validate::host_alias_syntax(&alias)?;
        let path = path.trim();
        validate_base_path(&format!("{key}[{alias}]"), path)?;
        out.insert(alias, path.to_string());
    }
    Ok(out)
}

/// Validate a `(key, value)` pair against the registry. `E_INVALID` on an
/// unknown key or a value of the wrong shape.
pub fn validate(key: &str, value: &str) -> Result<(), IpcError> {
    let spec = spec(key)
        .ok_or_else(|| IpcError::new(codes::E_INVALID, format!("unknown setting {key}")))?;
    let v = value.trim();
    // A person reads this beside the field, an agent beside the key: name both.
    let who = format!("{} ({key})", spec.label);
    match spec.kind {
        Kind::Bool if v == "true" || v == "false" => Ok(()),
        Kind::Bool => Err(IpcError::new(
            codes::E_INVALID,
            format!("{who} must be \"true\" or \"false\""),
        )),
        Kind::Secs if v.parse::<u64>().is_ok_and(|n| n <= MAX_SECS) => Ok(()),
        Kind::Secs => Err(IpcError::new(
            codes::E_INVALID,
            format!("{who} must be an integer number of seconds between 0 and {MAX_SECS}"),
        )),
        Kind::SecsMin(min)
            if v.parse::<u64>()
                .is_ok_and(|n| (min..=MAX_SECS).contains(&n)) =>
        {
            Ok(())
        }
        Kind::SecsMin(min) => Err(IpcError::new(
            codes::E_INVALID,
            format!("{who} must be an integer number of seconds between {min} and {MAX_SECS}"),
        )),
        Kind::Int { min, max } if v.parse::<u64>().is_ok_and(|n| (min..=max).contains(&n)) => {
            Ok(())
        }
        Kind::Int { min, max } => Err(IpcError::new(
            codes::E_INVALID,
            format!("{who} must be an integer between {min} and {max}"),
        )),
        Kind::ChoiceSet(options) => parse_choice_set(key, options, v).map(|_| ()),
        Kind::Choice(options) if options.contains(&v) => Ok(()),
        Kind::Choice(options) => Err(IpcError::new(
            codes::E_INVALID,
            format!("{who} must be one of: {}", options.join(", ")),
        )),
        Kind::PathMap => parse_path_map(key, v).map(|_| ()),
        Kind::IdSet => parse_id_set(v)
            .map(|_| ())
            .map_err(|e| IpcError::new(codes::E_INVALID, format!("{key} {}", e.message))),
        Kind::PriceMap => crate::service::usage::parse_price_overrides(v).map(|_| ()),
        Kind::Text { max } if v.len() <= max && !v.chars().any(char::is_control) => {
            if key == DECIDE_JEV_FLOORS {
                crate::service::decide::floor::parse(v)
                    .map_err(|e| IpcError::new(codes::E_INVALID, format!("{key}: {e}")))?;
            }
            if key == DECIDE_HAIKU_HOST && !v.is_empty() {
                crate::validate::host_alias_syntax(v).map_err(|e| {
                    IpcError::new(codes::E_INVALID, format!("{who}: {}", e.message))
                })?;
            }
            Ok(())
        }
        Kind::Text { max } => Err(IpcError::new(
            codes::E_INVALID,
            format!("{who} must be one line of at most {max} characters"),
        )),
        Kind::TimeRange => parse_time_range(v).map(|_| ()).ok_or_else(|| {
            IpcError::new(
                codes::E_INVALID,
                format!("{who} must be a time range like 22:00-07:30, or empty for none"),
            )
        }),
    }
}

/// `"22:00-07:30"` → minutes of the day `(1320, 450)`; `""` → `Some(None)`;
/// anything else → `None`. A range whose ends are equal is refused: it
/// would mean either nothing or the whole day.
pub fn parse_time_range(v: &str) -> Option<Option<(u16, u16)>> {
    let v = v.trim();
    if v.is_empty() {
        return Some(None);
    }
    let minute = |t: &str| -> Option<u16> {
        let (h, m) = t.trim().split_once(':')?;
        if h.is_empty() || h.len() > 2 || m.len() != 2 {
            return None;
        }
        let (h, m) = (h.parse::<u16>().ok()?, m.parse::<u16>().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    };
    let (from, until) = v.split_once('-')?;
    let (from, until) = (minute(from)?, minute(until)?);
    (from != until).then_some(Some((from, until)))
}

/// Pure: resolve a raw stored value (or `None`) against its spec, falling
/// back to the default when missing or malformed.
pub fn resolve(key: &str, raw: Option<&str>) -> String {
    let Some(spec) = spec(key) else {
        return raw.unwrap_or_default().to_string();
    };
    match raw.map(str::trim) {
        Some(v) if validate(key, v).is_ok() => v.to_string(),
        _ => spec.default.to_string(),
    }
}

pub fn get_bool(s: &Store, key: &str) -> bool {
    get_string(s, key) == "true"
}

/// Writing help (gap plan G4.6): `E_INVALID_STATE` naming the toggle when
/// the draft `key` gates is off, so a caller that skipped the UI's check
/// learns where to turn it on.
pub fn require_writing_help(s: &Store, key: &str) -> Result<(), IpcError> {
    if get_bool(s, key) {
        return Ok(());
    }
    let label = spec(key).map_or(key, |sp| sp.label);
    Err(IpcError::new(
        codes::E_INVALID_STATE,
        format!("{label} is off. Turn it on in Settings › Work & trackers › Writing help."),
    ))
}

pub fn get_secs(s: &Store, key: &str) -> u64 {
    get_string(s, key).parse().unwrap_or(0)
}

/// Effective value of a registered setting (stored or default).
pub fn get_string(s: &Store, key: &str) -> String {
    let raw = s.get_setting(key).ok().flatten();
    resolve(key, raw.as_deref())
}

/// The value `key` has for a session or host of `org` (org administration
/// phase C): the org's own value when the key is [`Spec::per_org`] and the
/// org set a valid one, else the fleet's ([`get_string`]).
pub fn get_string_for(s: &Store, key: &str, org: Option<i64>) -> String {
    if let (Some(org), Some(sp)) = (org, spec(key)) {
        if sp.per_org {
            if let Ok(Some(v)) = s.org_setting(org, key) {
                if validate(key, v.trim()).is_ok() {
                    return v.trim().to_string();
                }
            }
        }
    }
    get_string(s, key)
}

pub fn get_bool_for(s: &Store, key: &str, org: Option<i64>) -> bool {
    get_string_for(s, key, org) == "true"
}

/// Every org's own valid value of the per-org `key`, as `org id → value`:
/// for a pass that reads the key for many sessions at once.
pub fn org_values(s: &Store, key: &str) -> std::collections::HashMap<i64, String> {
    if !spec(key).is_some_and(|sp| sp.per_org) {
        return Default::default();
    }
    s.org_settings_for_key(key)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| validate(key, v.trim()).is_ok())
        .map(|(o, v)| (o, v.trim().to_string()))
        .collect()
}

/// One per-org setting as an org's page shows it: the setting described
/// with the FLEET's value, and the org's own value when it set one.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OrgSetting {
    pub setting: Descriptor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own: Option<String>,
}

/// Every per-org setting for org `org`, in display order.
pub fn org_settings(s: &Store, org: i64) -> Vec<OrgSetting> {
    let own = s.org_settings(org).unwrap_or_default();
    SPECS
        .iter()
        .filter(|sp| sp.per_org)
        .map(|sp| OrgSetting {
            setting: sp.describe(effective(s, sp)),
            own: own
                .get(sp.key)
                .map(|v| v.trim().to_string())
                .filter(|v| validate(sp.key, v).is_ok()),
        })
        .collect()
}

/// Set org `org`'s own value of the per-org `key`, or clear it (`None`:
/// inherit the fleet's), on behalf of `actor`. Validated and stored as a
/// fleet write is; audited under `<key>@org:<id>`.
pub fn set_for_org(
    s: &Store,
    org: i64,
    key: &str,
    value: Option<&str>,
    actor: Actor<'_>,
) -> Result<(), IpcError> {
    let Some(sp) = spec(key).filter(|sp| sp.per_org) else {
        return Err(IpcError::new(
            codes::E_INVALID,
            format!("{key} is not a setting an org can set for itself"),
        ));
    };
    let stored = value.map(|v| normalize(sp.key, v)).transpose()?;
    let before = s.org_setting(org, key)?;
    s.set_org_setting(org, key, stored.as_deref())?;
    if before != stored {
        s.insert_setting_audit(
            &format!("{key}@org:{org}"),
            before.as_deref(),
            stored.as_deref().unwrap_or(""),
            actor.word(),
            actor.detail(),
            None,
        )?;
    }
    s.emit_settings_changed(key);
    Ok(())
}

/// What a page shows for `spec`: the resolved value of an editable setting,
/// or, for a key another subsystem owns, its stored text as that owner wrote
/// it (else the default) — the owner may read spellings `resolve` would not.
fn effective(s: &Store, spec: &Spec) -> String {
    if spec.owned_by.is_some() {
        return s
            .get_setting(spec.key)
            .ok()
            .flatten()
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|| spec.default.to_string());
    }
    get_string(s, spec.key)
}

/// The `projects.base_path` map (empty when unset or malformed).
pub fn base_path_map(s: &Store) -> BTreeMap<String, String> {
    parse_path_map(PROJECTS_BASE_PATH, &get_string(s, PROJECTS_BASE_PATH)).unwrap_or_default()
}

/// Every registered setting with its effective value (stored or default),
/// plus the derived `PROJECTS_RESOLVED_BASE` preview.
pub fn read_all(s: &Store) -> BTreeMap<String, String> {
    let mut all: BTreeMap<String, String> = SPECS
        .iter()
        .map(|spec| (spec.key.to_string(), effective(s, spec)))
        .collect();
    all.insert(
        PROJECTS_LOCAL_ENV_BASE.to_string(),
        crate::service::projects::local_env_base().unwrap_or_default(),
    );
    let resolved = crate::service::projects::resolved_bases(s);
    all.insert(
        PROJECTS_RESOLVED_BASE.to_string(),
        serde_json::to_string(&resolved).unwrap_or_else(|_| "{}".into()),
    );
    all
}

/// A setting's value shape as `describe` presents it: the bounds and
/// options a form needs, with `Secs` and `SecsMin` folded into one `secs`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KindDesc {
    Bool,
    Secs { min: u64, max: u64 },
    Int { min: u64, max: u64 },
    Choice { options: &'static [&'static str] },
    ChoiceSet { options: &'static [&'static str] },
    PathMap,
    IdSet,
    PriceMap,
    Text { max: usize },
    TimeRange,
}

impl From<Kind> for KindDesc {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Bool => KindDesc::Bool,
            Kind::Secs => KindDesc::Secs {
                min: 0,
                max: MAX_SECS,
            },
            Kind::SecsMin(min) => KindDesc::Secs { min, max: MAX_SECS },
            Kind::Int { min, max } => KindDesc::Int { min, max },
            Kind::Choice(options) => KindDesc::Choice { options },
            Kind::ChoiceSet(options) => KindDesc::ChoiceSet { options },
            Kind::PathMap => KindDesc::PathMap,
            Kind::IdSet => KindDesc::IdSet,
            Kind::PriceMap => KindDesc::PriceMap,
            Kind::Text { max } => KindDesc::Text { max },
            Kind::TimeRange => KindDesc::TimeRange,
        }
    }
}

/// One registered setting with its metadata and effective value: what a
/// generated settings page renders and what an agent reads before it
/// proposes a change (`get_settings { describe: true }`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct Descriptor {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: KindDesc,
    pub default: &'static str,
    /// The effective value (stored, else the default).
    pub value: String,
    /// The effective value differs from the default.
    pub modified: bool,
    pub unit: Unit,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zero: Option<&'static str>,
    pub tags: &'static [Tag],
    pub danger: Danger,
    pub restart: Restart,
    pub ai: AiPolicy,
    /// Set for a key another subsystem owns: where it is changed. A page
    /// shows it read-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<&'static str>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub option_labels: &'static [(&'static str, &'static str)],
    /// An org may set its own value.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub per_org: bool,
    /// Where the value lives: what the row's scope pill says.
    pub scope: Scope,
    /// The orgs that set their own value of a per-org setting, by name: the
    /// pill says they override the fleet's. Only [`describe`] fills it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub org_values: Vec<OrgValue>,
}

/// One org's own value of a per-org setting, as a fleet page shows it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OrgValue {
    pub org_id: i64,
    pub org: String,
    pub value: String,
}

impl Spec {
    /// This spec described with `value` as its effective value.
    pub fn describe(&self, value: String) -> Descriptor {
        Descriptor {
            key: self.key,
            label: self.label,
            help: self.help,
            kind: self.kind.into(),
            default: self.default,
            modified: value != self.default,
            value,
            unit: self.unit,
            zero: self.zero,
            tags: self.tags,
            danger: self.danger,
            restart: self.restart,
            ai: self.ai,
            owned_by: self.owned_by,
            option_labels: self.option_labels,
            per_org: self.per_org,
            scope: self.scope(),
            org_values: Vec::new(),
        }
    }
}

/// Every registered setting described, in display order. The derived
/// read-only `projects.*` previews of [`read_all`] are not settings and are
/// left out.
pub fn describe(s: &Store) -> Vec<Descriptor> {
    // Org names once, for the per-org settings an org overrides. A store
    // that cannot list them shows no overrides rather than no settings.
    let orgs: BTreeMap<i64, String> = s
        .list_orgs()
        .unwrap_or_default()
        .into_iter()
        .map(|o| (o.id, o.name))
        .collect();
    SPECS
        .iter()
        .map(|spec| {
            let mut d = spec.describe(effective(s, spec));
            if spec.per_org && !orgs.is_empty() {
                d.org_values = overrides(s, spec, &orgs);
            }
            d
        })
        .collect()
}

/// The orgs that set their own valid value of `spec`, in org name order.
fn overrides(s: &Store, spec: &Spec, orgs: &BTreeMap<i64, String>) -> Vec<OrgValue> {
    let mut out: Vec<OrgValue> = org_values(s, spec.key)
        .into_iter()
        .filter_map(|(org_id, value)| {
            let org = orgs.get(&org_id)?.clone();
            Some(OrgValue { org_id, org, value })
        })
        .collect();
    out.sort_by(|a, b| {
        a.org
            .to_lowercase()
            .cmp(&b.org.to_lowercase())
            .then(a.org_id.cmp(&b.org_id))
    });
    out
}

/// Who wrote a setting, as the audit trail records it (design §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor<'a> {
    /// A person, in a settings page or a review.
    Person,
    /// A person on a paired device (declarative pages P6); the detail names
    /// the device's client.
    PersonVia(&'a str),
    /// An agent over the control API (the master token); the detail names it.
    Agent(&'a str),
    /// Fleet itself (a migration of a value, a background pass).
    System,
}

impl Actor<'_> {
    pub fn word(&self) -> &'static str {
        match self {
            Actor::Person | Actor::PersonVia(_) => "person",
            Actor::Agent(_) => "agent",
            Actor::System => "system",
        }
    }
    pub fn detail(&self) -> Option<&str> {
        match self {
            Actor::Agent(d) | Actor::PersonVia(d) => Some(d),
            _ => None,
        }
    }
}

/// Validate `value` for `key` and return the form it is stored in: a
/// `PathMap` trimmed with sorted keys, a `ChoiceSet` in option order, an
/// `IdSet` / `PriceMap` as canonical JSON, anything else trimmed.
pub fn normalize(key: &str, value: &str) -> Result<String, IpcError> {
    if let Some(how) = spec(key).and_then(|sp| sp.owned_by) {
        return Err(IpcError::new(
            codes::E_INVALID,
            format!("{key} is read-only here: change it with {how}"),
        ));
    }
    validate(key, value)?;
    let v = value.trim();
    Ok(match spec(key).map(|sp| sp.kind) {
        Some(Kind::PathMap) => serde_json::to_string(&parse_path_map(key, v)?)
            .map_err(|e| IpcError::new(codes::E_INVALID, e.to_string()))?,
        Some(Kind::ChoiceSet(options)) => parse_choice_set(key, options, v)?.join(","),
        Some(Kind::IdSet) => serde_json::to_string(&parse_id_set(v)?)
            .map_err(|e| IpcError::new(codes::E_INVALID, e.to_string()))?,
        Some(Kind::PriceMap) => {
            serde_json::to_string(&crate::service::usage::parse_price_overrides(v)?)
                .map_err(|e| IpcError::new(codes::E_INVALID, e.to_string()))?
        }
        _ => v.to_string(),
    })
}

/// The effective value of a registered key (stored, else its default), as
/// a page shows it. `None` for a key that is not registered.
pub fn effective_value(s: &Store, key: &str) -> Option<String> {
    spec(key).map(|sp| effective(s, sp))
}

/// Validate then persist one setting, as fleet itself ([`Actor::System`]).
/// A `PathMap` is stored normalised (trimmed paths, sorted keys).
pub fn set(s: &Store, key: &str, value: &str) -> Result<(), IpcError> {
    set_by(s, key, value, Actor::System, None)
}

/// Validate then persist one setting on behalf of `actor`. A registered
/// key's write that changes the stored value is recorded in the audit trail
/// with `proposal`, the proposal it applies, if any.
pub fn set_by(
    s: &Store,
    key: &str,
    value: &str,
    actor: Actor<'_>,
    proposal: Option<i64>,
) -> Result<(), IpcError> {
    let stored = normalize(key, value)?;
    if key == DECIDE_HAIKU_HOST && !stored.is_empty() && s.get_host_row(&stored)?.is_none() {
        // A host nobody has: the second opinion would quietly never be asked.
        return Err(IpcError::new(
            codes::E_INVALID,
            format!("no host called {stored}: the second opinion asks a host in the fleet"),
        ));
    }
    let before = if spec(key).is_some() {
        Some(s.get_setting(key)?)
    } else {
        None
    };
    s.set_setting(key, &stored)?;
    if let Some(before) = before {
        if before.as_deref() != Some(stored.as_str()) {
            s.insert_setting_audit(
                key,
                before.as_deref(),
                &stored,
                actor.word(),
                actor.detail(),
                proposal,
            )?;
        }
    }
    s.emit_settings_changed(key);
    if key == HEALTH_CONTEXT_RED_PCT {
        // The hub's `/events` stamps `needs_attention` without a store; keep
        // its threshold equal to the one `list_sessions` now reads.
        s.context_red_pct_changed(crate::service::health::context_red_pct(s));
    }
    if key.starts_with("update.") {
        // A new track or check interval wakes the hub's channel refresh.
        crate::service::update::settings_changed(key);
    }
    Ok(())
}

/// Persist one setting on behalf of the subsystem that owns it
/// ([`Spec::owned_by`]): the write [`set_by`] refuses for such a key, with
/// the same audit row (a real change of a registered key only) and the same
/// `settings:changed`. The owner validated the value; it is stored as given.
/// Review w20-10: the Control API switches were written with a bare
/// `set_setting`, so Settings › History never showed them.
pub fn set_owned(s: &Store, key: &str, value: &str, actor: Actor<'_>) -> Result<(), IpcError> {
    let before = s.get_setting(key)?;
    if before.as_deref() == Some(value) {
        return Ok(());
    }
    s.set_setting(key, value)?;
    if spec(key).is_some() {
        s.insert_setting_audit(
            key,
            before.as_deref(),
            value,
            actor.word(),
            actor.detail(),
            None,
        )?;
    }
    s.emit_settings_changed(key);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review w20-10: the owner's write of a read-only key is audited once
    /// per real change, where `set` refuses the key outright.
    #[test]
    fn an_owners_write_of_its_own_key_is_audited() {
        let s = Store::open_in_memory().unwrap();
        let key = crate::mcp::guard::SETTING_CONFIRM_DESTRUCTIVE;
        assert!(set(&s, key, "true").is_err());
        set_owned(&s, key, "true", Actor::Person).unwrap();
        set_owned(&s, key, "true", Actor::Person).unwrap();
        set_owned(&s, key, "false", Actor::Person).unwrap();
        assert_eq!(s.get_setting(key).unwrap().as_deref(), Some("false"));
        let n: i64 = s
            .conn_ref()
            .query_row(
                "SELECT COUNT(*) FROM setting_audit WHERE key = ?1",
                [key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2);
    }

    /// 11.9: quiet hours are a range of minutes that may wrap past
    /// midnight; empty means none.
    #[test]
    fn a_time_range_is_two_clock_times_or_nothing() {
        assert_eq!(parse_time_range(""), Some(None));
        assert_eq!(parse_time_range("22:00-07:30"), Some(Some((1320, 450))));
        assert_eq!(parse_time_range(" 9:05 - 17:00 "), Some(Some((545, 1020))));
        for bad in [
            "22:00",
            "24:00-07:00",
            "22:60-07:00",
            "7-8",
            "08:00-08:00",
            "a:bc-07:00",
        ] {
            assert_eq!(parse_time_range(bad), None, "{bad}");
        }
        assert!(validate(NOTIFY_QUIET_HOURS, "22:00-07:00").is_ok());
        assert!(validate(NOTIFY_QUIET_HOURS, "late").is_err());
        assert!(validate(NOTIFY_QUIET_EXCEPT, "failed,needs_you").is_ok());
        assert!(validate(NOTIFY_DESKTOP, "nonsense").is_err());
    }

    /// `text` with its comments removed: whole `//` lines, and `/* … */` and
    /// `<!-- … -->` blocks (also across lines). Line structure is kept.
    fn code_only(text: &str) -> String {
        const BLOCKS: [(&str, &str); 2] = [("/*", "*/"), ("<!--", "-->")];
        let mut out = String::new();
        let mut in_block: Option<&str> = None;
        for line in text.lines() {
            let mut rest = line;
            let mut kept = String::new();
            loop {
                if let Some(close) = in_block {
                    match rest.find(close) {
                        Some(p) => {
                            rest = &rest[p + close.len()..];
                            in_block = None;
                        }
                        None => break,
                    }
                } else {
                    let open = BLOCKS
                        .iter()
                        .filter_map(|(o, c)| rest.find(o).map(|p| (p, *o, *c)))
                        .min_by_key(|(p, _, _)| *p);
                    match open {
                        Some((p, o, c)) => {
                            kept.push_str(&rest[..p]);
                            rest = &rest[p + o.len()..];
                            in_block = Some(c);
                        }
                        None => {
                            kept.push_str(rest);
                            break;
                        }
                    }
                }
            }
            if !kept.trim_start().starts_with("//") {
                out.push_str(&kept);
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn code_only_drops_every_comment_form() {
        let text = "  a: 'x.key',\n\
                    // b: 'y.key',\n\
                    /* c: 'z.key', */ d\n\
                    /*\n e: 'w.key',\n*/\n\
                    <!-- SETTING_KEYS.hidden -->\n\
                    <input value={SETTING_KEYS.shown} />\n";
        let code = code_only(text);
        assert!(code.contains("a: 'x.key',"));
        assert!(code.contains(" d"));
        assert!(code.contains("SETTING_KEYS.shown"));
        for gone in ["y.key", "z.key", "w.key", "SETTING_KEYS.hidden"] {
            assert!(!code.contains(gone), "{gone} survived: {code}");
        }
    }

    /// Every editable setting has a `SETTING_KEYS` entry and a matching
    /// `SETTING_DEFAULTS` value in `fleet_settings.ts`.
    #[test]
    fn every_spec_is_mirrored_in_fleet_settings_ts() {
        // Where a setting is SHOWN is the page specs' business
        // (`pages::tests::every_setting_has_one_home`); the frontend still
        // keeps a typed key and a default for every editable setting, for the
        // components that read one before `get_fleet_settings` answers.
        let ts = code_only(&crate::repo_files::read("src/lib/fleet_settings.ts"));
        for spec in SPECS.iter().filter(|s| s.owned_by.is_none()) {
            // `  camelName: 'the.key',` (SETTING_DEFAULTS lines start with a quote).
            let entry = format!(": '{}',", spec.key);
            assert!(
                ts.lines()
                    .any(|l| l.trim_end().ends_with(&entry) && !l.trim_start().starts_with('\'')),
                "{} has no SETTING_KEYS entry in src/lib/fleet_settings.ts",
                spec.key
            );
            assert!(
                ts.contains(&format!("'{}': '{}',", spec.key, spec.default)),
                "{}: SETTING_DEFAULTS must mirror the backend default {:?}",
                spec.key,
                spec.default
            );
        }
    }

    #[test]
    fn retention_windows_default_to_d21_and_zero_keeps_forever() {
        for (key, default) in [
            (WORK_RETENTION_JOURNAL_DAYS, "365"),
            (WORK_RETENTION_TRACKER_ITEMS_DAYS, "180"),
            (WORK_RETENTION_TIMELINE_WORK_EVENTS_DAYS, "180"),
        ] {
            assert_eq!(resolve(key, None), default, "{key}");
            for ok in ["0", "1", "3650"] {
                assert!(validate(key, ok).is_ok(), "{key}={ok}");
            }
            for bad in ["3651", "-1", "1.5", "forever", ""] {
                assert_eq!(
                    validate(key, bad).unwrap_err().code,
                    codes::E_INVALID,
                    "{key}={bad}"
                );
            }
        }
        // M2's key is superseded: no longer writable through the registry.
        assert!(spec(LEGACY_WORK_JOURNAL_DAYS).is_none());
        assert_eq!(
            validate(LEGACY_WORK_JOURNAL_DAYS, "90").unwrap_err().code,
            codes::E_INVALID
        );
    }

    #[test]
    fn tidy_settings_default_to_suggest_only_with_safe_reasons() {
        assert_eq!(resolve(WORK_AUTO_TIDY, None), "false");
        assert_eq!(resolve(WORK_TIDY_DONE_DAYS, None), "2");
        assert_eq!(resolve(WORK_TIDY_IDLE_HOURS, None), "4");
        assert_eq!(resolve(WORK_TIDY_IDLE_UNLINKED_DAYS, None), "7");
        assert!(validate(WORK_TIDY_IDLE_UNLINKED_DAYS, "1").is_ok());
        assert!(validate(WORK_TIDY_IDLE_UNLINKED_DAYS, "90").is_ok());
        for bad in ["0", "91", "-3", "a week"] {
            assert!(
                validate(WORK_TIDY_IDLE_UNLINKED_DAYS, bad).is_err(),
                "{bad}"
            );
        }
        assert_eq!(
            resolve(WORK_AUTO_TIDY_REASONS, None),
            "done_idle,pr_merged_idle"
        );
        assert!(validate(WORK_AUTO_TIDY_REASONS, "").is_ok(), "none");
        assert!(validate(WORK_AUTO_TIDY_REASONS, " not_planned , done_idle").is_ok());
        for bad in [
            "duplicate_worktree",
            "ghost_expiring",
            "idle_unlinked",
            "done_idle,kill",
        ] {
            assert_eq!(
                validate(WORK_AUTO_TIDY_REASONS, bad).unwrap_err().code,
                codes::E_INVALID,
                "{bad}"
            );
        }
        assert!(validate(WORK_TIDY_DONE_DAYS, "0").is_err());
        let s = Store::open_in_memory().unwrap();
        set(
            &s,
            WORK_AUTO_TIDY_REASONS,
            "not_planned,done_idle,done_idle",
        )
        .unwrap();
        assert_eq!(
            get_string(&s, WORK_AUTO_TIDY_REASONS),
            "done_idle,not_planned"
        );
    }

    #[test]
    fn move_transcript_cap_is_a_bounded_integer_of_mib() {
        assert_eq!(spec(MOVE_MAX_TRANSCRIPT_MB).unwrap().default, "200");
        for ok in ["1", "200", "4096", " 50 "] {
            assert!(validate(MOVE_MAX_TRANSCRIPT_MB, ok).is_ok(), "{ok}");
        }
        for bad in ["0", "4097", "-1", "abc", "1.5", ""] {
            assert!(validate(MOVE_MAX_TRANSCRIPT_MB, bad).is_err(), "{bad}");
        }
        // A stored garbage value resolves to the default.
        assert_eq!(resolve(MOVE_MAX_TRANSCRIPT_MB, Some("0")), "200");
        assert_eq!(resolve(MOVE_MAX_TRANSCRIPT_MB, Some("64")), "64");
    }

    #[test]
    fn carry_settings_have_specs_defaults_and_bounds() {
        assert_eq!(spec(MOVE_MAX_BUNDLE_MB).unwrap().default, "500");
        assert_eq!(spec(MOVE_IGNORED_ENTRY_KB).unwrap().default, "1024");
        assert_eq!(spec(MOVE_IGNORED_TOTAL_MB).unwrap().default, "20");
        for key in [
            MOVE_MAX_BUNDLE_MB,
            MOVE_IGNORED_ENTRY_KB,
            MOVE_IGNORED_TOTAL_MB,
        ] {
            assert!(validate(key, "1").is_ok(), "{key}");
            assert!(validate(key, "0").is_err(), "{key}");
            assert!(validate(key, "abc").is_err(), "{key}");
        }
        assert!(validate(MOVE_MAX_BUNDLE_MB, "4096").is_ok());
        assert!(validate(MOVE_MAX_BUNDLE_MB, "4097").is_err());
        assert!(validate(MOVE_IGNORED_ENTRY_KB, "1048576").is_ok());
        assert!(validate(MOVE_IGNORED_ENTRY_KB, "1048577").is_err());
        assert!(validate(MOVE_IGNORED_TOTAL_MB, "1024").is_ok());
        assert!(validate(MOVE_IGNORED_TOTAL_MB, "1025").is_err());
        assert_eq!(resolve(MOVE_IGNORED_TOTAL_MB, None), "20");
        assert_eq!(resolve(MOVE_IGNORED_TOTAL_MB, Some("5")), "5");
    }

    #[test]
    fn session_state_cap_has_a_spec_a_default_and_bounds() {
        assert_eq!(spec(MOVE_MAX_SESSION_STATE_MB).unwrap().default, "200");
        assert!(validate(MOVE_MAX_SESSION_STATE_MB, "1").is_ok());
        assert!(validate(MOVE_MAX_SESSION_STATE_MB, "0").is_err());
        assert!(validate(MOVE_MAX_SESSION_STATE_MB, "4096").is_ok());
        assert!(validate(MOVE_MAX_SESSION_STATE_MB, "4097").is_err());
        assert_eq!(resolve(MOVE_MAX_SESSION_STATE_MB, Some("50")), "50");
    }

    #[test]
    fn wait_max_mins_has_a_spec_a_default_and_a_week_bound() {
        assert_eq!(spec(MOVE_WAIT_MAX_MINS).unwrap().default, "240");
        assert!(validate(MOVE_WAIT_MAX_MINS, "1").is_ok());
        assert!(validate(MOVE_WAIT_MAX_MINS, "0").is_err());
        assert!(validate(MOVE_WAIT_MAX_MINS, "10080").is_ok());
        assert!(validate(MOVE_WAIT_MAX_MINS, "10081").is_err());
        assert_eq!(resolve(MOVE_WAIT_MAX_MINS, None), "240");
        assert_eq!(resolve(MOVE_WAIT_MAX_MINS, Some("60")), "60");
    }

    #[test]
    fn every_default_validates_against_its_own_spec() {
        for spec in SPECS {
            assert!(validate(spec.key, spec.default).is_ok(), "{}", spec.key);
        }
    }

    #[test]
    fn validate_rejects_unknown_keys_and_bad_shapes() {
        assert_eq!(validate("mcp.token", "x").unwrap_err().code, "E_INVALID");
        assert_eq!(validate(GC_ENABLED, "yes").unwrap_err().code, "E_INVALID");
        assert_eq!(
            validate(GC_BG_IDLE_SECS, "-1").unwrap_err().code,
            "E_INVALID"
        );
        assert_eq!(
            validate(GC_BG_IDLE_SECS, "1.5").unwrap_err().code,
            "E_INVALID"
        );
        assert!(validate(GC_BG_IDLE_SECS, " 3600 ").is_ok());
        assert!(validate(GC_BG_IDLE_SECS, &MAX_SECS.to_string()).is_ok());
        assert_eq!(
            validate(GC_BG_IDLE_SECS, &(MAX_SECS + 1).to_string())
                .unwrap_err()
                .code,
            "E_INVALID"
        );
        assert!(validate(PLAYBOOK_PRESS_ENTER, "true").is_ok());
    }

    /// Review w15-4: the refusal a row shows names the setting as the row
    /// does, with the key beside it for an agent.
    #[test]
    fn a_refusal_names_the_setting_by_its_label() {
        let e = validate(UPDATE_CHECK_INTERVAL_SECS, "1").unwrap_err();
        assert!(
            e.message
                .starts_with("Update check interval (update.check_interval_secs) must be"),
            "{}",
            e.message
        );
    }

    /// Review w15-11: a second-opinion host is an alias the fleet has; a
    /// typo is refused instead of quietly never asking.
    #[test]
    fn the_second_opinion_host_must_be_a_known_host() {
        assert_eq!(
            validate(DECIDE_HAIKU_HOST, "no spaces").unwrap_err().code,
            "E_INVALID"
        );
        assert!(validate(DECIDE_HAIKU_HOST, "").is_ok());
        let s = Store::open_in_memory().unwrap();
        let e = set(&s, DECIDE_HAIKU_HOST, "mercuy").unwrap_err();
        assert_eq!(e.code, "E_INVALID");
        assert!(e.message.contains("no host called mercuy"), "{}", e.message);
        s.upsert_host("mercury").unwrap();
        set(&s, DECIDE_HAIKU_HOST, "mercury").unwrap();
        set(&s, DECIDE_HAIKU_HOST, "").unwrap();
    }

    #[test]
    fn layout_accepts_only_known_choices() {
        assert!(validate(PROJECTS_LAYOUT, "github").is_ok());
        assert!(validate(PROJECTS_LAYOUT, " flat ").is_ok());
        assert_eq!(
            validate(PROJECTS_LAYOUT, "gitlab").unwrap_err().code,
            "E_INVALID"
        );
        assert_eq!(resolve(PROJECTS_LAYOUT, Some("nope")), "github");
    }

    #[test]
    fn base_path_accepts_absolute_and_home_relative() {
        for ok in [
            "/srv/repos",
            "~",
            "~/code",
            "~/projects/github.com",
            "/a/./b",
        ] {
            assert!(validate_base_path("p", ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn base_path_rejects_relative_traversal_and_control_chars() {
        for bad in [
            "",
            "code",
            "./code",
            "~user/code",
            "-oProxyCommand=x",
            "/srv/../etc",
            "~/..",
            "/srv/a\nb",
            "/srv/a\u{7}b",
        ] {
            assert_eq!(
                validate_base_path("p", bad).unwrap_err().code,
                "E_INVALID",
                "{bad:?}"
            );
        }
        assert!(validate_base_path("p", &format!("/{}", "a".repeat(MAX_PATH_LEN))).is_err());
    }

    #[test]
    fn path_map_validates_aliases_paths_and_shape() {
        assert!(validate(PROJECTS_BASE_PATH, "{}").is_ok());
        assert!(validate(PROJECTS_BASE_PATH, r#"{"local":"/srv","vps-1":"~/code"}"#).is_ok());
        for bad in [
            "",
            "[]",
            "\"/srv\"",
            r#"{"local":1}"#,
            r#"{"-oProxy":"/srv"}"#,
            r#"{"local":"relative"}"#,
            r#"{"local":"/a/../b"}"#,
        ] {
            assert_eq!(
                validate(PROJECTS_BASE_PATH, bad).unwrap_err().code,
                "E_INVALID",
                "{bad}"
            );
        }
        // garbage stored value falls back to "no overrides"
        assert_eq!(resolve(PROJECTS_BASE_PATH, Some("{oops")), "{}");
    }

    #[test]
    fn resolve_falls_back_to_default_on_missing_or_garbage() {
        assert_eq!(resolve(GC_ENABLED, None), "false");
        assert_eq!(resolve(GC_ENABLED, Some("maybe")), "false");
        assert_eq!(resolve(GC_ENABLED, Some("true")), "true");
        assert_eq!(resolve(GC_WORK_IDLE_SECS, Some("abc")), "0");
        assert_eq!(resolve(GC_SHELL_IDLE_SECS, None), "604800");
    }

    #[test]
    fn store_roundtrip_and_read_all_defaults() {
        let s = Store::open_in_memory().unwrap();
        let all = read_all(&s);
        // every spec plus the two derived projects preview entries
        assert_eq!(all.len(), SPECS.len() + 2);
        assert!(all.contains_key(PROJECTS_LOCAL_ENV_BASE));
        assert_eq!(
            set(&s, PROJECTS_LOCAL_ENV_BASE, "/x").unwrap_err().code,
            "E_INVALID"
        );
        assert_eq!(all[GC_BG_IDLE_SECS], "86400");
        assert_eq!(all[PROJECTS_BASE_PATH], "{}");
        assert_eq!(all[PROJECTS_LAYOUT], "github");
        assert!(all[PROJECTS_RESOLVED_BASE].contains("\"local\""));
        assert!(!get_bool(&s, GC_ENABLED));
        assert_eq!(get_secs(&s, GC_SWEEP_INTERVAL_SECS), 300);

        set(&s, GC_ENABLED, "true").unwrap();
        set(&s, GC_BG_IDLE_SECS, "60").unwrap();
        assert!(get_bool(&s, GC_ENABLED));
        assert_eq!(get_secs(&s, GC_BG_IDLE_SECS), 60);
        assert_eq!(set(&s, "nope", "1").unwrap_err().code, "E_INVALID");
        // the derived preview key is not writable
        assert_eq!(
            set(&s, PROJECTS_RESOLVED_BASE, "{}").unwrap_err().code,
            "E_INVALID"
        );
    }

    #[test]
    fn usage_settings_default_on_and_validate_price_overrides() {
        let s = Store::open_in_memory().unwrap();
        assert!(get_bool(&s, USAGE_ENABLED));
        assert_eq!(get_secs(&s, USAGE_INTERVAL_SECS), 300);
        assert_eq!(get_string(&s, USAGE_PRICES_JSON), "{}");
        assert_eq!(
            validate(USAGE_PRICES_JSON, r#"{"opus":{"input":1}}"#)
                .unwrap_err()
                .code,
            "E_INVALID"
        );
        set(
            &s,
            USAGE_PRICES_JSON,
            r#" {"Opus-4-1":{"input":15,"output":75,"cache_write":30,"cache_read":1.5}} "#,
        )
        .unwrap();
        // Stored normalised: lower-cased keys.
        assert!(get_string(&s, USAGE_PRICES_JSON).starts_with(r#"{"opus-4-1":"#));
        assert_eq!(resolve(USAGE_PRICES_JSON, Some("garbage")), "{}");
        set(&s, USAGE_INTERVAL_SECS, "0").unwrap();
        assert_eq!(get_secs(&s, USAGE_INTERVAL_SECS), 0);
    }

    #[test]
    fn path_map_is_stored_normalised() {
        let s = Store::open_in_memory().unwrap();
        set(
            &s,
            PROJECTS_BASE_PATH,
            r#" {"vps":" ~/code ","local":"/srv"} "#,
        )
        .unwrap();
        assert_eq!(
            s.get_setting(PROJECTS_BASE_PATH).unwrap().as_deref(),
            Some(r#"{"local":"/srv","vps":"~/code"}"#)
        );
        assert_eq!(base_path_map(&s)["vps"], "~/code");
        // a rejected write leaves the stored value alone
        assert!(set(&s, PROJECTS_BASE_PATH, r#"{"vps":"../x"}"#).is_err());
        assert_eq!(base_path_map(&s)["vps"], "~/code");
    }

    #[test]
    fn repair_on_tick_defaults_off_with_a_ten_minute_cadence() {
        let s = Store::open_in_memory().unwrap();
        assert!(!get_bool(&s, REPAIR_AUTO_ON_TICK));
        assert_eq!(get_secs(&s, REPAIR_TICK_INTERVAL_SECS), 600);
        set(&s, REPAIR_AUTO_ON_TICK, "true").unwrap();
        set(&s, REPAIR_TICK_INTERVAL_SECS, "60").unwrap();
        assert!(get_bool(&s, REPAIR_AUTO_ON_TICK));
        assert_eq!(get_secs(&s, REPAIR_TICK_INTERVAL_SECS), 60);
        assert_eq!(
            validate(REPAIR_AUTO_ON_TICK, "on").unwrap_err().code,
            "E_INVALID"
        );
        // No "repair on every pass": the cadence has a 60 s floor.
        for bad in ["0", "59", "-1", "abc"] {
            assert_eq!(
                validate(REPAIR_TICK_INTERVAL_SECS, bad).unwrap_err().code,
                "E_INVALID",
                "{bad}"
            );
        }
        assert!(validate(REPAIR_TICK_INTERVAL_SECS, &MAX_SECS.to_string()).is_ok());
        assert_eq!(resolve(REPAIR_TICK_INTERVAL_SECS, Some("0")), "600");
    }

    #[test]
    fn decide_settings_default_to_off() {
        assert_eq!(resolve(DECIDE_JEV_ENABLED, None), "false");
        assert_eq!(resolve(DECIDE_JEV_UNASSIGNED, None), "false");
        assert_eq!(resolve(DECIDE_JEV_STATUS_MAP, None), "off");
        assert_eq!(resolve(DECIDE_JEV_WORK_LINK, None), "off");
        assert_eq!(resolve(DECIDE_JEV_START_PROJECT, None), "off");
        assert_eq!(resolve(DECIDE_JEV_SIBLING_REPOS, None), "off");
        assert_eq!(resolve(DECIDE_JEV_DUPLICATE, None), "off");
        assert_eq!(resolve(DECIDE_JEV_WORK_PLACEMENT, None), "off");
        assert_eq!(resolve(DECIDE_JEV_RELATED_SESSION, None), "off");
        assert_eq!(resolve(DECIDE_JEV_CONTROL_ROUTE, None), "off");
        assert_eq!(resolve(DECIDE_JEV_SUMMARY_CHECK, None), "off");
        assert_eq!(resolve(DECIDE_JEV_TURN_OUTCOME, None), "off");
        assert_eq!(resolve(DECIDE_JEV_UNASSIGNED_REPLY, None), "false");
        assert!(validate(DECIDE_JEV_TURN_OUTCOME, "auto").is_err());
        assert_eq!(resolve(DECIDE_JEV_MISSION_TRIAGE, None), "off");
        assert_eq!(resolve(DECIDE_JEV_ROUTINE_RUN_OUTCOME, None), "off");
        assert!(validate(DECIDE_JEV_ROUTINE_RUN_OUTCOME, "auto").is_err());
        assert!(validate(DECIDE_JEV_SIBLING_REPOS, "assist").is_ok());
        assert!(validate(DECIDE_JEV_SIBLING_REPOS, "auto").is_err());
        assert_eq!(resolve(DECIDE_JEV_HOST_PLACEMENT, None), "off");
        assert_eq!(resolve(DECIDE_JEV_QUICK_ANSWER, None), "off");
        assert_eq!(resolve(DECIDE_JEV_ADOPT_TARGET, None), "off");
        assert_eq!(resolve(DECIDE_JEV_RESTORE_TARGET, None), "off");
        assert_eq!(resolve(DECIDE_JEV_MAIN_TICKET, None), "off");
        assert_eq!(resolve(DECIDE_JEV_TRACKER_DUPLICATE, None), "off");
        assert_eq!(resolve(DECIDE_JEV_RESUME_OR_NEW, None), "off");
        assert_eq!(resolve(DECIDE_JEV_RESTORE_TIMING, None), "off");
        assert!(validate(DECIDE_JEV_RESTORE_TIMING, "auto").is_err());
        assert!(validate(DECIDE_JEV_RESUME_OR_NEW, "auto").is_err());
        assert!(validate(DECIDE_JEV_MAIN_TICKET, "auto").is_err());
        assert!(validate(DECIDE_JEV_RESTORE_TARGET, "auto").is_err());
        assert_eq!(resolve(DECIDE_JEV_MODEL, None), "jev-1.13.0");
        assert_eq!(resolve(DECIDE_RETENTION_DAYS, None), "90");
        // `auto` is not offered yet (D36), nor is a free-text model.
        assert!(validate(DECIDE_JEV_WORK_LINK, "auto").is_err());
        assert!(validate(DECIDE_JEV_STATUS_MAP, "shadow").is_ok());
        assert!(validate(DECIDE_JEV_MODEL, "jev-9; rm -rf").is_err());
        assert!(validate(DECIDE_JEV_TIMEOUT_MS, "50").is_err());
        assert!(validate(DECIDE_JEV_DAILY_TOKEN_BUDGET, "0").is_ok());
    }

    /// The metadata every generated page and doc reads (design
    /// `2026-09-28-declarative-pages-design.md`): a label and help for every
    /// setting, a unit that fits its kind, `zero` only where 0 is allowed,
    /// and no agent write where a change needs confirming.
    /// Org administration phase C: a per-org key reads the org's own valid
    /// value, else the fleet's; a key that is not per-org ignores any row;
    /// the write is validated and audited under `<key>@org:<id>`.
    #[test]
    fn describe_says_where_each_value_lives_and_which_orgs_override_it() {
        let s = Store::open_in_memory().unwrap();
        let zeta = s.add_org("zeta", None, false).unwrap().id;
        let acme = s.add_org("Acme", None, false).unwrap().id;
        s.add_org("Idle", None, false).unwrap();
        set_for_org(&s, zeta, WORK_SUMMARY_MODEL, Some("opus"), Actor::Person).unwrap();
        set_for_org(&s, acme, WORK_SUMMARY_MODEL, Some("sonnet"), Actor::Person).unwrap();
        // A stored value the gate would refuse is not shown as an override.
        s.set_org_setting(acme, BUDGET_ORG_DAILY_USD, Some("lots"))
            .unwrap();
        let all = describe(&s);
        let of = |key: &str| all.iter().find(|d| d.key == key).unwrap();

        let summary = of(WORK_SUMMARY_MODEL);
        assert_eq!(summary.scope, Scope::Org);
        let names: Vec<(&str, &str)> = summary
            .org_values
            .iter()
            .map(|o| (o.org.as_str(), o.value.as_str()))
            .collect();
        assert_eq!(
            names,
            [("Acme", "sonnet"), ("zeta", "opus")],
            "by name, any case"
        );
        assert!(of(BUDGET_ORG_DAILY_USD).org_values.is_empty());
        assert_eq!(of(GC_ENABLED).scope, Scope::Fleet);
        assert_eq!(of(crate::mcp::SETTING_PORT).scope, Scope::Process);

        let json = serde_json::to_value(of(GC_ENABLED)).unwrap();
        assert_eq!(json["scope"], "fleet");
        assert!(
            json.get("org_values").is_none(),
            "absent when no org overrides"
        );
        let json = serde_json::to_value(summary).unwrap();
        assert_eq!(json["scope"], "org");
        assert_eq!(json["org_values"][0]["org"], "Acme");
    }

    #[test]
    fn every_owned_key_is_a_process_s_own() {
        for sp in SPECS.iter().filter(|sp| sp.owned_by.is_some()) {
            assert!(
                sp.key.starts_with("hub.") || sp.key.starts_with("mcp."),
                "{}: an owned key outside hub.* / mcp.* is not a process's own; give Scope a case for it",
                sp.key
            );
            assert!(!sp.per_org, "{}", sp.key);
        }
    }

    #[test]
    fn a_per_org_setting_reads_the_orgs_own_value_else_the_fleets() {
        let s = Store::open_in_memory().unwrap();
        let org = s.add_org("Acme", None, false).unwrap().id;
        set(&s, WORK_SUMMARY_MODEL, "sonnet").unwrap();
        assert_eq!(get_string_for(&s, WORK_SUMMARY_MODEL, Some(org)), "sonnet");
        set_for_org(&s, org, WORK_SUMMARY_MODEL, Some("opus"), Actor::Person).unwrap();
        assert_eq!(get_string_for(&s, WORK_SUMMARY_MODEL, Some(org)), "opus");
        assert_eq!(get_string_for(&s, WORK_SUMMARY_MODEL, None), "sonnet");
        assert!(
            set_for_org(&s, org, WORK_SUMMARY_MODEL, Some("gpt"), Actor::Person).is_err(),
            "validated like a fleet write"
        );
        assert!(
            set_for_org(&s, org, GC_ENABLED, Some("false"), Actor::Person).is_err(),
            "not a per-org key"
        );
        let views = org_settings(&s, org);
        let summary = views
            .iter()
            .find(|v| v.setting.key == WORK_SUMMARY_MODEL)
            .unwrap();
        assert_eq!(
            (summary.setting.value.as_str(), summary.own.as_deref()),
            ("sonnet", Some("opus"))
        );
        assert!(views.iter().all(|v| v.setting.per_org));
        assert_eq!(
            org_values(&s, WORK_SUMMARY_MODEL)
                .get(&org)
                .map(String::as_str),
            Some("opus")
        );
        // Clearing inherits again.
        set_for_org(&s, org, WORK_SUMMARY_MODEL, None, Actor::Person).unwrap();
        assert_eq!(get_string_for(&s, WORK_SUMMARY_MODEL, Some(org)), "sonnet");
        let audit = s
            .setting_audit(&format!("{WORK_SUMMARY_MODEL}@org:{org}"), 10)
            .unwrap();
        assert_eq!(audit.len(), 2, "{audit:?}");
    }

    #[test]
    fn every_spec_has_consistent_metadata() {
        let mut labels = std::collections::BTreeSet::new();
        for spec in SPECS {
            let k = spec.key;
            assert!(
                !spec.label.is_empty() && spec.label.len() <= 40,
                "{k}: label must be 1-40 chars"
            );
            assert!(
                labels.insert(spec.label),
                "{k}: label {:?} is not unique",
                spec.label
            );
            assert!(
                spec.help.ends_with('.') && !spec.help.contains('\n') && spec.help.len() <= 300,
                "{k}: help must be one short paragraph ending in a full stop"
            );
            assert!(
                !spec.help.contains('<') && !spec.help.contains('|'),
                "{k}: help is plain text (no markup, no table pipes)"
            );
            match spec.kind {
                Kind::Secs | Kind::SecsMin(_) => assert!(
                    matches!(
                        spec.unit,
                        Unit::Seconds | Unit::Minutes | Unit::Hours | Unit::Days
                    ),
                    "{k}: a seconds value needs a time unit to be shown in"
                ),
                Kind::Int { .. } => assert!(spec.unit != Unit::None, "{k}: an Int needs a unit"),
                _ => assert_eq!(spec.unit, Unit::None, "{k}: only numbers have a unit"),
            }
            let zero_allowed = matches!(spec.kind, Kind::Secs | Kind::Int { min: 0, .. });
            assert!(
                spec.zero.is_none() || zero_allowed,
                "{k}: `zero` names what 0 means, but 0 is not allowed"
            );
            if !spec.option_labels.is_empty() {
                let options: Vec<&str> = match spec.kind {
                    Kind::Choice(o) | Kind::ChoiceSet(o) => o.to_vec(),
                    _ => panic!("{k}: option labels on a kind with no options"),
                };
                let labelled: Vec<&str> = spec.option_labels.iter().map(|(v, _)| *v).collect();
                assert_eq!(labelled, options, "{k}: label every option, in order");
            }
            if spec.owned_by.is_some() {
                assert_eq!(
                    spec.ai,
                    AiPolicy::Never,
                    "{k}: an agent never writes a key it does not own"
                );
                assert_eq!(
                    spec.danger,
                    Danger::None,
                    "{k}: nothing to confirm on a read-only key"
                );
            }
            if let Danger::Confirm(message) = spec.danger {
                assert!(
                    message.ends_with('.'),
                    "{k}: a confirm message is a sentence"
                );
                assert_eq!(
                    spec.ai,
                    AiPolicy::Never,
                    "{k}: an agent never makes a confirmed change"
                );
            }
        }
    }

    #[test]
    fn update_settings_are_in_the_user_guide() {
        let guide = crate::repo_files::read("docs/updates.md");
        let rows: BTreeMap<&str, &str> = guide
            .lines()
            .filter_map(|l| {
                let rest = l.strip_prefix("| `update.")?;
                let key_len = rest.find('`')?;
                Some((&l[3..3 + "update.".len() + key_len], l))
            })
            .collect();
        let specs: Vec<&Spec> = SPECS
            .iter()
            .filter(|s| s.key.starts_with("update."))
            .collect();
        assert!(!specs.is_empty(), "no update.* settings registered");
        for spec in &specs {
            let row = rows.get(spec.key).unwrap_or_else(|| {
                panic!(
                    "docs/updates.md → Settings has no row for `{}` (default `{}`); add one",
                    spec.key, spec.default
                )
            });
            let cells: Vec<&str> = row.split('|').map(str::trim).collect();
            assert_eq!(
                cells.get(2).copied(),
                Some(format!("`{}`", spec.default).as_str()),
                "docs/updates.md: the default of `{}` is `{}` in code",
                spec.key,
                spec.default
            );
        }
        for key in rows.keys() {
            assert!(
                specs.iter().any(|s| s.key == *key),
                "docs/updates.md lists `{key}`, which is not a registered setting"
            );
        }
    }

    /// A validated write emits `settings:changed` with the key; a refused
    /// one emits nothing.
    #[test]
    fn a_write_emits_settings_changed() {
        let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
        let s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
        bus.take();
        set(&s, WORK_RECENT_DAYS, "30").unwrap();
        assert!(set(&s, WORK_RECENT_DAYS, "soon").is_err());
        assert!(set(&s, crate::mcp::SETTING_ENABLED, "true").is_err());
        assert_eq!(
            bus.take(),
            vec![format!("settings:changed:{WORK_RECENT_DAYS}")]
        );
    }

    /// Secrets, key material and internal state never enter the registry,
    /// so `describe`, the docs and every page stay blind to them.
    #[test]
    fn never_registered_keys_stay_out() {
        for key in [
            crate::mcp::SETTING_TOKEN,
            crate::service::hub::SETTING_TLS_KEY,
            crate::service::hub::SETTING_TLS_CERT,
            crate::service::operator::SETTING_OPERATOR_TOKEN_SHA,
            crate::service::operator::SETTING_OPERATOR_SESSION,
            crate::service::operator::SETTING_OPERATOR_HOST,
            crate::service::operator_login::SETTING_OPERATOR_LOGIN,
            crate::service::address::FLEET_ID_KEY,
            crate::service::quick_replies::SETTING_KEY,
            "hub.client_plaintext_token",
        ] {
            assert!(spec(key).is_none(), "{key} must never be registered");
        }
    }

    /// D-P7: a key another subsystem owns is described as it is stored and
    /// refused on write, with where it is changed.
    #[test]
    fn owned_keys_are_shown_as_stored_and_refused_on_write() {
        let s = Store::open_in_memory().unwrap();
        s.set_setting(crate::service::hub::SETTING_LOCAL_HOST, " no ")
            .unwrap();
        let d = describe(&s)
            .into_iter()
            .find(|d| d.key == crate::service::hub::SETTING_LOCAL_HOST)
            .unwrap();
        assert_eq!(d.value, "no", "the owner's spelling, not the default");
        assert!(d.owned_by.is_some());
        let err = set(&s, crate::mcp::guard::SETTING_CONFIRM_DESTRUCTIVE, "true").unwrap_err();
        assert!(err.message.contains("read-only here"), "{}", err.message);
        assert_eq!(
            s.get_setting(crate::mcp::guard::SETTING_CONFIRM_DESTRUCTIVE)
                .unwrap(),
            None,
            "nothing written"
        );
    }

    #[test]
    fn describe_carries_the_value_and_marks_a_changed_one_modified() {
        let s = Store::open_in_memory().unwrap();
        let all = describe(&s);
        assert_eq!(all.len(), SPECS.len());
        assert!(all.iter().all(|d| !d.modified && d.value == d.default));

        set(&s, WORK_RECENT_DAYS, "30").unwrap();
        let d = describe(&s)
            .into_iter()
            .find(|d| d.key == WORK_RECENT_DAYS)
            .unwrap();
        assert!(d.modified);
        assert_eq!(d.value, "30");
        assert_eq!(d.kind, KindDesc::Int { min: 1, max: 365 });

        let json = serde_json::to_value(&d).unwrap();
        assert_eq!(json["kind"]["type"], "int");
        assert_eq!(json["unit"], "days");
        assert_eq!(json["danger"]["level"], "none");
        assert_eq!(json["ai"], "suggest");

        let gc = serde_json::to_value(spec(GC_ENABLED).unwrap().describe("false".into())).unwrap();
        assert_eq!(gc["danger"]["level"], "confirm");
        assert_eq!(gc["ai"], "never");
        let secs = serde_json::to_value(
            spec(REPAIR_TICK_INTERVAL_SECS)
                .unwrap()
                .describe("600".into()),
        )
        .unwrap();
        assert_eq!(
            secs["kind"],
            serde_json::json!({"type": "secs", "min": 60, "max": MAX_SECS})
        );
    }
}
