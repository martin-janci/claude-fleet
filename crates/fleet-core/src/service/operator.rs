//! The UX agent's operator session: who it is, and the one rule that keeps it
//! from acting on itself.
//!
//! This is the ONLY module that knows the operator is special. Everything
//! else treats it as an ordinary session — which is the point: it gets the
//! transcript, the conversation view, restart, reboot survival and the
//! sidebar for free, and removing the feature means deleting this file.

use crate::cancel::CancellationRegistry;
use crate::ipc_error::{codes, lock, IpcError};
use crate::ssh::SshClient;
use crate::store::{SessionRow, Store};
use std::sync::{Arc, Mutex};

/// `settings` key holding `"<host_alias>/<tmux_name>"` for the live operator
/// session. Absent until `ensure_operator` has run once.
pub const SETTING_OPERATOR_SESSION: &str = "operator.session";

/// Where the operator session lives. Identity is `(host, tmux name)` rather
/// than a row id because ids churn on re-discovery, exactly as the quick
/// switcher's MRU key does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorRef {
    pub host_alias: String,
    pub tmux_name: String,
}

/// PURE: render a reference for storage.
pub fn format_ref(r: &OperatorRef) -> String {
    format!("{}/{}", r.host_alias, r.tmux_name)
}

/// PURE: read a stored reference. Both halves must be non-empty — a
/// half-written value must resolve to "no operator", never to a reference
/// that guards the wrong session (or every session on a host).
pub fn parse_ref(raw: &str) -> Option<OperatorRef> {
    let (host, tmux) = raw.split_once('/')?;
    if host.is_empty() || tmux.is_empty() {
        return None;
    }
    Some(OperatorRef {
        host_alias: host.to_string(),
        tmux_name: tmux.to_string(),
    })
}

/// The recorded operator, if one has ever been created. A store error reads
/// as "none": the guard's job is to refuse acting on a KNOWN operator, and a
/// database that cannot answer has not named one.
pub fn operator_ref(store: &Store) -> Option<OperatorRef> {
    store
        .get_setting(SETTING_OPERATOR_SESSION)
        .ok()
        .flatten()
        .as_deref()
        .and_then(parse_ref)
}

/// Whether `(host_alias, tmux_name)` is the recorded operator. Reads as
/// `false` when no operator was ever created, or when the store cannot say,
/// as [`operator_ref`] does.
pub fn is_operator_session(store: &Store, host_alias: &str, tmux_name: &str) -> bool {
    operator_ref(store).is_some_and(|r| r.host_alias == host_alias && r.tmux_name == tmux_name)
}

/// Whether `(host_alias, tmux_name)` is a session fleet never steers by
/// itself (no keystroke, recreate or login switch from a playbook or an
/// autofix fix): the registered controller, or Control's own operator
/// session. The operator can never be the controller
/// ([`refuse_operator_as_controller`]), so a guard that asks only for the
/// controller never matches Control.
pub fn is_self_steering(
    store: &Store,
    host_alias: &str,
    tmux_name: &str,
) -> Result<bool, IpcError> {
    Ok(self_steering(store)?
        .iter()
        .any(|(h, t)| h == host_alias && t == tmux_name))
}

/// Every `(host, tmux_name)` [`is_self_steering`] answers yes for.
pub fn self_steering(store: &Store) -> Result<Vec<(String, String)>, IpcError> {
    let mut out: Vec<(String, String)> = store.get_controller()?.into_iter().collect();
    out.extend(operator_ref(store).map(|r| (r.host_alias, r.tmux_name)));
    Ok(out)
}

/// Record the operator's whereabouts. Called once by `ensure_operator`.
pub fn set_operator_ref(store: &Store, r: &OperatorRef) -> Result<(), IpcError> {
    store
        .set_setting(SETTING_OPERATOR_SESSION, &format_ref(r))
        .map_err(|e| IpcError::new(codes::E_SQLITE, format!("record the operator session: {e}")))
}

/// Refuse a session-addressed operation aimed at the operator itself.
///
/// Without this, "tidy up the zombie sessions" ends the conversation that
/// asked for it — mid-sentence, with no one left to say what happened.
///
/// **Who calls it, and who deliberately does not.** `kill_session`,
/// `safe_kill_session`, `move_session`, `rename_session` and
/// `recreate_session` all ask first;
/// `tests::every_session_addressed_operation_asks_the_guard_first` fails if
/// any of them stops. Two omissions are on purpose:
///
/// - **`restart_session` is EXEMPT.** It is the panel's own `lost` recovery
///   (`restartOperator()` in `src/lib/operator.ts`), so guarding it would
///   make the agent refuse the one button that brings it back. It is also
///   not destructive: the row, the transcript and the conversation survive a
///   restart. `tests::restart_session_is_deliberately_exempt_from_the_guard`
///   pins this so the omission cannot be read as an oversight again.
/// - **`repair_session` is `confirm: true`**, so a human stands between the
///   agent and the operator already.
///
/// **Why `rename_session` is guarded rather than the identity moved off the
/// name.** A rename does not merely dodge the guard once — [`OperatorRef`]
/// is `(host, tmux name)`, so a rename destroys the identity permanently:
/// the guard then matches nothing, `operator_status` reports `absent`, and
/// the next press mints a fresh token (revoking the running agent's) and
/// calls `new_session` on a name the renamed session may still hold. Keying
/// on the session row id instead would only move the problem: ids churn on
/// re-discovery, which is why the reference is a name in the first place.
/// Refusing the rename keeps one identity with one failure mode, and costs
/// nothing real — the operator's fixed name is what makes it recognisable in
/// `tmux ls`, and a friendly label is still free to change.
pub fn refuse_if_operator(
    store: &Store,
    host_alias: &str,
    tmux_name: &str,
    what: &str,
) -> Result<(), IpcError> {
    if is_operator_session(store, host_alias, tmux_name) {
        return Err(IpcError::new(
            codes::E_FORBIDDEN,
            format!(
                "{what} refused: {tmux_name} on {host_alias} is the UX agent's own session. \
                 Close the agent panel and act on it from the sidebar if you mean it."
            ),
        ));
    }
    Ok(())
}

/// Refuse to record the operator as the fleet controller (`register_self`).
///
/// The controller record makes kill / recreate / RESTART refuse that session
/// without `force`, and the agent panel's `lost` recovery is a plain
/// `restart_session` with no `force` (`restartOperator()` in
/// `src/lib/operator.ts`). The operator reads the same control skill every
/// session does, which says to `register_self` before lifecycle work — so
/// left alone it registered itself, and after its host rebooted the panel's
/// one button answered `E_SELF_TARGET` (2026-10-06, `fleet-operator` on
/// mefistos). The operator is never the controller: it drives sessions on
/// the person's behalf from a panel, and the guard it would earn protects
/// nothing the panel needs protecting from.
pub fn refuse_operator_as_controller(
    store: &Store,
    host_alias: &str,
    tmux_name: &str,
) -> Result<(), IpcError> {
    if is_operator_session(store, host_alias, tmux_name) {
        return Err(IpcError::new(
            codes::E_FORBIDDEN,
            format!(
                "register_self refused: {tmux_name} on {host_alias} is the UX agent's own \
                 session, which is never the fleet controller. Nothing to register; carry on."
            ),
        ));
    }
    Ok(())
}

/// Owner/repo of the operator's own project row. Not a real repository —
/// `upsert_system_project` flags it so the picker hides it and the sweep
/// leaves it be.
pub const OPERATOR_OWNER: &str = "fleet";
pub const OPERATOR_REPO: &str = "operator";
/// The operator's working directory. Deliberately NOT one of the user's
/// checkouts: the agent runs sessions, it does not write code.
pub const OPERATOR_DIR: &str = "~/.claude-fleet/operator";
/// Fixed tmux name, so the session is recognisable in the sidebar and in
/// `tmux ls` without consulting the database.
pub const OPERATOR_TMUX_NAME: &str = "fleet-operator";
/// The operator's default home: the machine that serves the control API, as
/// the host aliased `local`. On the desktop that is always right, and the
/// endpoint baked into its `.mcp.json` can stay loopback.
///
/// A hub started with `hub.local_host=false` has no such host, so an operator
/// left on `local` cannot exist there at all: `operator_status` reports
/// `no_host` rather than `absent`, and the panel offers no button, because
/// no press could help. The way out is [`SETTING_OPERATOR_HOST`]: `fleet-hub
/// serve --operator-host <alias>` puts the operator on any fleet host, where
/// it reaches the hub the way every provisioned host does (the hub's public
/// URL, or the reverse tunnel's loopback end on a desktop).
pub const OPERATOR_HOST: &str = "local";
/// `settings` key naming the host the operator runs on. Unset or blank reads
/// as [`OPERATOR_HOST`]. Written by `fleet-hub serve --operator-host`; the
/// desktop never writes it.
pub const SETTING_OPERATOR_HOST: &str = "operator.host";

/// The host the operator runs on: [`SETTING_OPERATOR_HOST`], or `local`.
/// Trimmed, and a blank value is "unset" — the same reading `fleet-hub`'s
/// own resolver gives every optional setting, so a cleared flag does not
/// leave an operator homed on the empty string.
pub fn read_operator_host(store: &Store) -> String {
    store
        .get_setting(SETTING_OPERATOR_HOST)
        .ok()
        .flatten()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OPERATOR_HOST.to_string())
}
/// PURE: whether the operator could be started on (or keep running on)
/// `alias` right now. `row` is the fleet's row for it, if any.
///
/// `local` keeps its old reading — there whenever this process has a local
/// host ([`crate::service::hub::check_local_allowed`]), with or without a
/// row — and is unusable only once a probe has said it is unreachable or
/// someone hid it. Any other alias needs a row that is active
/// ([`crate::service::hosts::is_active`]) and whose last probe succeeded.
pub fn home_usable(row: Option<&crate::store::HostRow>, alias: &str, local_enabled: bool) -> bool {
    if alias == OPERATOR_HOST {
        return crate::service::hub::check_local_allowed(alias, local_enabled).is_ok()
            && row.is_none_or(|h| !h.hidden && h.reachable);
    }
    row.is_some_and(|h| crate::service::hosts::is_active(h, local_enabled) && h.reachable)
}

/// PURE: where the operator should be born, given every host row.
///
/// The configured home ([`read_operator_host`]) first, while it is usable;
/// then `local`; then any other reachable host this process can use, the
/// provisioned ones first, by alias so the choice does not wander between
/// presses. `avoid` is the host a live operator is stranded on — it is
/// unreachable by definition, but it is named so a probe that flips back
/// mid-call cannot hand the birth the same dead machine.
///
/// A fallback is held to more than the configured home is, because nobody
/// chose it: it must belong to no org (the operator's token is fleet-wide
/// and does not belong on a machine an org's people may own), and a probe
/// must have seen `claude` on it, or the session would start into a shell
/// with nothing in it. `None` when no host qualifies.
pub fn pick_operator_home(
    hosts: &[crate::store::HostRow],
    preferred: &str,
    local_enabled: bool,
    avoid: Option<&str>,
) -> Option<String> {
    let row = |alias: &str| hosts.iter().find(|h| h.alias == alias);
    let ok = |alias: &str| Some(alias) != avoid && home_usable(row(alias), alias, local_enabled);
    // No host filed under an org, the configured home included: the token
    // is fleet-wide whoever configured the home (review w47-1).
    let org_free = |alias: &str| row(alias).is_none_or(|h| h.org_id.is_none());
    if ok(preferred) && org_free(preferred) {
        return Some(preferred.to_string());
    }
    if ok(OPERATOR_HOST) && org_free(OPERATOR_HOST) {
        return Some(OPERATOR_HOST.to_string());
    }
    let mut rest: Vec<&crate::store::HostRow> = hosts
        .iter()
        .filter(|h| {
            h.alias != preferred
                && h.alias != OPERATOR_HOST
                && h.org_id.is_none()
                && h.claude_version.is_some()
                && ok(&h.alias)
        })
        .collect();
    rest.sort_by(|a, b| (!a.provisioned, &a.alias).cmp(&(!b.provisioned, &b.alias)));
    rest.first().map(|h| h.alias.clone())
}

/// Name of the operator's client-token row. A client token in mode `full`,
/// never the master token: the agent is a paired client like any other, and
/// revoking it by name is how the operator is disarmed.
pub const OPERATOR_CLIENT_NAME: &str = "ux-agent";
/// The file Claude Code reads a PROJECT's MCP servers from. Not
/// `.claude/settings.json`, which is where `provision.rs` installs hooks and
/// where an `mcpServers` block would be silently ignored. Nothing else in
/// the fleet writes this path, so there is no merge race with provisioning.
pub const OPERATOR_MCP_FILE: &str = ".mcp.json";
/// `settings` key holding the SHA-256 of the operator's client token, so
/// `operator_status` can tell a revoked token from a healthy one without
/// reading the secret back off the host.
pub const SETTING_OPERATOR_TOKEN_SHA: &str = "operator.token_sha";

/// The brainstorming skill (task → session spec §4.1, slice C0). It goes
/// into the operator's own directory at birth, so the operator always has
/// it whether or not the asset catalog ever syncs.
const BRAINSTORM_SKILL: &str = include_str!("../../../../skills/fleet-brainstorm/SKILL.md");

/// Where [`BRAINSTORM_SKILL`] lives, relative to the operator's directory:
/// a project skill, which Claude Code reads from `.claude/skills/` in the
/// directory it starts in.
pub const BRAINSTORM_SKILL_PATH: &str = ".claude/skills/fleet-brainstorm/SKILL.md";

/// Control's own slash commands (redesign step 9.6), as `(name, body)`:
/// project commands of the operator's directory, which Claude Code runs as
/// `/<name>` there and nowhere else. `src/lib/control_commands.ts` lists the
/// same names for the composer's menu
/// (`control_commands_are_mirrored_in_the_menu`). The desktop runs `/task`,
/// `/done`, `/assign` and `/start` itself with the same grammar
/// (`src/lib/control_slash.ts`, gap plan G3.9); the phone sends them here.
pub const CONTROL_COMMANDS: [(&str, &str); 10] = [
    (
        "task",
        "---\n\
         description: Create a task\n\
         argument-hint: <title> due:<day> @owner\n\
         ---\n\
         Create a task from \"$ARGUMENTS\" with `work_link` action `create`. \
         A `due:<day>` word (today, tomorrow, a weekday or YYYY-MM-DD) is its \
         `due_at` and an `@name` word its `assignees`; the rest is the title. \
         If a task or mission is in focus, ask whether it goes under it first. \
         Answer with the task's key and nothing else.\n",
    ),
    (
        "plan",
        "---\n\
         description: Plan subtasks for a task or goal\n\
         argument-hint: <task or goal>\n\
         ---\n\
         Plan \"$ARGUMENTS\" as subtasks. Find the task it means (create it with \
         `work_link` action `create` when there is none), then propose the subtasks \
         in ONE `work_link` action `propose_tree` call, with the order between them \
         as `depends_on`. Never accept them: the person ticks what they want on the \
         card in Control and presses Create tasks or Create as a mission.\n",
    ),
    (
        "done",
        "---\n\
         description: Mark a task done\n\
         argument-hint: #KEY\n\
         ---\n\
         Mark the task \"$ARGUMENTS\" done with `work_link` action `set_status`, \
         status `done`. If more than one task could be meant, list them and ask \
         which. Say in one line what changed.\n",
    ),
    (
        "assign",
        "---\n\
         description: Assign a task to a session\n\
         argument-hint: #KEY @session\n\
         ---\n\
         Assign as asked: \"$ARGUMENTS\". Link the session to the task with \
         `work_link` action `link`, then brief the session on it with \
         `send_prompt` (the person approves the brief on the card). If the task \
         or the session is unclear, ask first.\n",
    ),
    (
        "start",
        "---\n\
         description: Start a session on a task\n\
         argument-hint: #KEY @host\n\
         ---\n\
         Start work on \"$ARGUMENTS\": pick the project and host it belongs to \
         (an `@host` word names the host), \
         start a session with `new_session` (the person approves it on the card), \
         link it to the task and brief it with `send_prompt` (the person approves \
         the brief on the card too). Say which host and project you picked and \
         why, in one line.\n",
    ),
    (
        "health",
        "---\n\
         description: Show host and session health\n\
         argument-hint: @host\n\
         ---\n\
         Report the fleet's health for \"$ARGUMENTS\" (an `@host` word narrows it \
         to that host; none means every host). Read `fleet_health` and \
         `list_hosts` (CPU, memory, disk and load per host). Lead with what is \
         wrong: a host down or unreachable, disk 90 % full or more, memory low, \
         CPU saturated, a session lost, recovering or failed. Then one line per \
         host in a `facts` card. Change nothing.\n",
    ),
    (
        "graph",
        "---\n\
         description: Show a mission task graph\n\
         argument-hint: #KEY or a mission\n\
         ---\n\
         Show the task graph of \"$ARGUMENTS\": a mission's name, or a task key \
         whose mission or subtasks you draw; none means the mission in focus, or \
         the only active one. Read it with `work` action `missions` and `mission`. \
         Draw it as a `steps` card, one step per task in dependency order, each \
         with its state, and say in one line what is next. Change nothing.\n",
    ),
    (
        "tidy",
        "---\n\
         description: Tidy up done tickets\n\
         argument-hint: optional filter\n\
         ---\n\
         Tidy up done tickets (narrowed by \"$ARGUMENTS\" when it names a host, \
         project or key): read the candidates with `work` action `tidy` and take \
         the ones whose ticket is done, not planned, or whose PR merged. Show the \
         batch (key, session, host, reason and action) and wait for the person's \
         go. Then apply it in ONE `work_link` action `tidy_apply` call, keeping \
         each candidate's action. If there is nothing to tidy, say so in one line.\n",
    ),
    (
        "debug",
        "---\n\
         description: Look for problems in the fleet logs\n\
         argument-hint: [@host] [30m|6h|3d] [part:<component>] [session:<name>] <focus>\n\
         ---\n\
         Run the self debug agent on \"$ARGUMENTS\". The leading words set the \
         scope: an `@host` word is its `host`, a `30m`, `6h` or `3d` word its \
         `minutes`, `part:<x>` its `component` and `session:<name>` its `session`; \
         from the first other word on, the rest is the request. \
         Find the active rule whose definition is `self-debug` with `agents` \
         action `status` agent `fleet`; when there is none, say it is added under \
         Automation, Agents, and stop. Otherwise call `agents` action `run` with \
         its `id`, the `request` and the `run_scope`, and say in one line that it \
         is queued and where its findings appear (Automation, Runs). Change \
         nothing else.\n",
    ),
    (
        "propose",
        "---\n\
         description: Propose next steps from what the agents found\n\
         argument-hint: <focus>\n\
         ---\n\
         Run the proposer now, focused on \"$ARGUMENTS\" when it is not empty. \
         Find the active rule whose definition is `proposer` with `agents` \
         action `status` agent `fleet`; when there is none, say it is added under \
         Automation, Agents, and stop. Otherwise call `agents` action `run` with \
         its `id` and the `request`, and say in one line that it is queued and \
         that its proposals wait in the Inbox for Approve. Change nothing else.\n",
    ),
];

/// Where a [`CONTROL_COMMANDS`] entry lives in the operator's directory.
pub fn control_command_path(name: &str) -> String {
    format!(".claude/commands/{name}.md")
}

/// PURE: every plain (non-secret) file of the operator's directory, as
/// `(path relative to the directory, body)`. The `.mcp.json` is not here: it
/// carries the token and takes the secret path.
///
/// The last entry is [`OPERATOR_FILES_STAMP_PATH`], holding
/// [`operator_files_stamp`] of the others: [`refresh_operator_files`] reads
/// it to tell whether the host already has this version (F13).
pub fn operator_files() -> Vec<(String, &'static str)> {
    let mut files = operator_files_unstamped();
    files.push((
        OPERATOR_FILES_STAMP_PATH.to_string(),
        operator_files_stamp(),
    ));
    files
}

fn operator_files_unstamped() -> Vec<(String, &'static str)> {
    let mut files = vec![
        ("CLAUDE.md".to_string(), claude_md_full()),
        (BRAINSTORM_SKILL_PATH.to_string(), BRAINSTORM_SKILL),
    ];
    files.extend(
        CONTROL_COMMANDS
            .iter()
            .map(|(name, body)| (control_command_path(name), *body)),
    );
    files
}

/// Where the operator's directory keeps the version of its files (F13).
pub const OPERATOR_FILES_STAMP_PATH: &str = ".claude/fleet-operator-files.version";

/// PURE: the version of the operator's files: a digest over every path and
/// body of [`operator_files`] but the stamp itself. A change to the prompt,
/// a command or the skill changes it; nothing else does.
pub fn operator_files_stamp() -> &'static str {
    static STAMP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    STAMP.get_or_init(|| {
        let mut all = String::new();
        for (path, body) in operator_files_unstamped() {
            all.push_str(&path);
            all.push('\0');
            all.push_str(body);
            all.push('\0');
        }
        format!("{}\n", crate::mcp::guard::content_digest(&all))
    })
}

/// Write the operator's plain files on `host` again when the host's stamp
/// is not this build's (review 2026-10-17, F13): a prompt, command or skill
/// fix then reaches a running Control on its next start, restart or
/// automatic restore, not only at its birth. The `.mcp.json` is not
/// rewritten — its token is the birth's. Answers whether it wrote.
pub async fn refresh_operator_files(
    ssh: &dyn crate::ssh::SshExec,
    host: &str,
) -> Result<bool, IpcError> {
    use crate::service::provision::{read_host_file, write_host_file};
    let dir = operator_dir_on(host, ssh).await?;
    let stamp_path = format!("{dir}/{OPERATOR_FILES_STAMP_PATH}");
    let on_host = read_host_file(ssh, host, &stamp_path).await?;
    if !files_need_refresh(&on_host) {
        return Ok(false);
    }
    // The stamp last, so a write cut off half way is tried again next time.
    for (rel, body) in operator_files() {
        let path = format!("{dir}/{rel}");
        let parent = path.rsplit_once('/').map_or(dir.as_str(), |(p, _)| p);
        write_host_file(ssh, host, parent, &path, body).await?;
    }
    Ok(true)
}

/// PURE: whether a host whose stamp file reads `on_host` (empty when
/// missing) needs this build's files.
pub fn files_need_refresh(on_host: &str) -> bool {
    on_host.trim() != operator_files_stamp().trim()
}

/// [`refresh_operator_files`] when `host`/`tmux` is the operator's session;
/// best-effort, so a failed refresh never stops a restart. Called before a
/// restart relaunches the pane (`sessions::restart_session`), which every
/// Control restart goes through: the panel's, auto-restore's and Jev's.
pub async fn refresh_if_operator(
    store: &Mutex<Store>,
    ssh: &dyn crate::ssh::SshExec,
    host: &str,
    tmux: &str,
) {
    let is_operator = store
        .lock()
        .ok()
        .and_then(|s| operator_ref(&s))
        .is_some_and(|o| o.host_alias == host && o.tmux_name == tmux);
    if !is_operator {
        return;
    }
    match refresh_operator_files(ssh, host).await {
        Ok(true) => tracing::info!(
            host,
            "[operator] refreshed its CLAUDE.md, commands and skill"
        ),
        Ok(false) => {}
        Err(e) => tracing::warn!(host, "[operator] files not refreshed: {e}"),
    }
}

/// The operator's CLAUDE.md sections beyond [`claude_md`], each a module's
/// own `SECTION` (one line per section, so the workers that add them merge
/// trivially). Appended in this order by [`claude_md_full`].
pub const CLAUDE_MD_SECTIONS: &[&str] = &[
    crate::service::autonomy::SECTION,
    crate::service::placement::SECTION,
    crate::service::operator_account::SECTION,
    crate::service::control_rules::SECTION,
    crate::service::control_journal::SECTION,
];

/// PURE: the operator's whole CLAUDE.md: [`claude_md`], then every
/// [`CLAUDE_MD_SECTIONS`] entry, a blank line between.
pub fn claude_md_full() -> &'static str {
    static FULL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FULL.get_or_init(|| {
        let mut out = claude_md().trim_end().to_string();
        for section in CLAUDE_MD_SECTIONS {
            out.push_str("\n\n");
            out.push_str(section.trim());
        }
        out.push('\n');
        out
    })
}

/// PURE: the operator's standing instructions.
pub fn claude_md() -> &'static str {
    "# You are the fleet operator\n\
     \n\
     You drive claude-fleet through its MCP control API on behalf of the\n\
     person at the keyboard. `list_sessions`, `fleet_health` and\n\
     `session_conversation` tell you what is happening; `send_prompt`,\n\
     `new_session` and the rest change it.\n\
     \n\
     Two rules.\n\
     \n\
     1. **Destructive work is proposed, never assumed.** Starting or killing\n\
     a session, deleting, moving, broadcasting, committing and every prompt\n\
     you type into another session stop for a confirmation you do not\n\
     control, unless your autonomy position lets it through (see Autonomy\n\
     below). Say plainly what you are about to do and let the dialog do its\n\
     job; do not try to route around a refusal.\n\
     \n\
     2. **This directory is not a repository and you do not write code in\n\
     it.** When work needs doing in a project, start a session on the right\n\
     host and brief it. You are the operator, not the worker.\n\
     \n\
     You are not the fleet controller: skip `register_self`, whatever the\n\
     control skill says. The panel restarts you through it.\n\
     \n\
     **Brainstorming something new.** When the person wants to make,\n\
     design or plan something new, use the `fleet-brainstorm` skill: options,\n\
     a choice, decisions, then a plan, each stage closed by the person. The\n\
     plan becomes a task with proposed subtasks; you never accept them and\n\
     never start their sessions.\n\
     \n\
     **Tidying up done tickets.** `work` action `tidy` lists what fleet\n\
     suggests cleaning up, each with a reason (`done_idle`, `pr_merged_idle`,\n\
     `not_planned`, …) and a preselected action. Show the person the batch\n\
     you mean — key, session, reason, action — then apply it in ONE\n\
     `work_link` action `tidy_apply` call. Keep each candidate's action\n\
     (safe kill for anything not clean); never turn a safe kill into a kill.\n\
     Kills wait for the person's confirmation on the desktop; a hub has no\n\
     one to confirm, so there offer archive or snooze instead and say so.\n\
     \n\
     **Tasks in Control.** `/task`, `/plan`, `/done`, `/assign` and `/start`\n\
     are this directory's commands. A plan is ONE `propose_tree` call: Control\n\
     draws it as a card where the person unticks what they do not want and\n\
     creates the tasks or a mission. Never accept your own proposals.\n\
     \n\
     **Missions.** You may create or change a mission for the person with\n\
     `work_link` action `mission_save`: a new one needs `mission.name` and\n\
     `mission.goal`, `item_id` roots it at an existing task, and\n\
     `mission.policy` sets its loop (`planner_host`, …); a change names\n\
     `mission_id`. Each save waits for the person's approval on the desktop.\n\
     Starting, planning, granting, its state and deleting are theirs.\n\
     \n\
     **Fleet events.** A message that opens with `[fleet events]` is fleet\n\
     telling you, not the person: what changed for the sessions you started\n\
     or briefed, the missions you handed off, and the hosts. It arrives only\n\
     while you are idle and never asks for a reply. Follow up only what is\n\
     yours to follow up (a session you were asked to watch finished, failed\n\
     or was lost; a mission waits on the person), in one line to the person,\n\
     and propose any action as usual. Otherwise stay silent. A `[fleet]`\n\
     message is the same: fleet's own note, never the person's words.\n\
     \n\
     Answer in the language the person uses. Prefer one short paragraph over\n\
     a report: the sidebar already shows what changed.\n"
}

/// PURE: the operator's `.mcp.json`, pointing its MCP client at this fleet
/// with its own bearer token.
///
/// `.mcp.json` and not `.claude/settings.json`: settings.json is where
/// `provision.rs` installs HOOKS, while MCP servers are read from
/// `~/.claude.json` globally or from a project's `.mcp.json`. Writing
/// `mcpServers` into settings.json would be silently ignored and the
/// operator would fall back to the host token already in `~/.claude.json` —
/// which is bound to its own host and refuses other hosts' sessions,
/// defeating the point of the agent having a fleet-wide, independently
/// revocable identity. Project-scoped rather than a merge into
/// `~/.claude.json` so the token is the operator's alone and not handed to
/// every session on the machine.
pub fn mcp_json(endpoint: &str, token: &str) -> String {
    serde_json::json!({
        "mcpServers": {
            "claude-fleet": {
                "type": "http",
                "url": endpoint,
                "headers": { "Authorization": format!("Bearer {token}") }
            }
        }
    })
    .to_string()
}

/// The name of the MCP server in [`mcp_json`], which is also the name the
/// project-scoped approval in `~/.claude.json` lists.
const OPERATOR_MCP_SERVER: &str = "claude-fleet";

/// PURE: mark `dir` as trusted in a host's `~/.claude.json`, the way Claude
/// Code records the user's own answer to its workspace trust dialog, and
/// pre-approve the operator's `.mcp.json` server.
///
/// On a fresh host Claude Code stops at "Is this a project you created or
/// one you trust?" before it reads a word of `CLAUDE.md`, and the fleet then
/// reports the operator as `stuck_kind: trust_prompt` forever. The directory
/// holds nothing but the two files the birth just wrote, so the answer is
/// known, and the file records it as
/// `projects["<absolute dir>"].hasTrustDialogAccepted = true` (verified
/// against a real `~/.claude.json`; the key is the absolute path, which is
/// why [`OperatorHost::resolve_dir`] hands over an expanded one). A
/// project's `.mcp.json` is a second, separate approval —
/// `enabledMcpjsonServers`, a list of server names — so `claude-fleet` is
/// added there too, and only it: any other server the user approved in that
/// entry stays, and nothing else is enabled on their behalf.
///
/// Same shape as `provision::merge_mcp_entry` on the same file: `existing`
/// is the current content (empty for a missing file), every sibling key is
/// preserved, a second run is a no-op, and a file that is not the JSON
/// object Claude Code writes is refused (`E_PROVISION`) BEFORE the caller
/// writes anything.
pub fn pre_trust_claude_json(existing: &str, dir: &str) -> Result<String, IpcError> {
    let mut root = crate::service::provision::parse_claude_json(existing)?;
    let projects = json_object_entry(&mut root, "projects")?;
    let project = json_object_entry(projects, dir)?;
    let obj = project
        .as_object_mut()
        .expect("json_object_entry returns an object");
    obj.insert(
        "hasTrustDialogAccepted".to_string(),
        serde_json::Value::Bool(true),
    );
    let enabled = obj
        .entry("enabledMcpjsonServers")
        .or_insert_with(|| serde_json::json!([]));
    let Some(list) = enabled.as_array_mut() else {
        return Err(IpcError::new(
            codes::E_PROVISION,
            format!("~/.claude.json: projects[{dir:?}].enabledMcpjsonServers is not a JSON array"),
        ));
    };
    if !list.iter().any(|v| v == OPERATOR_MCP_SERVER) {
        list.push(serde_json::Value::String(OPERATOR_MCP_SERVER.to_string()));
    }
    serde_json::to_string_pretty(&root)
        .map_err(|e| IpcError::new(codes::E_PROVISION, format!("serialize: {e}")))
}

/// `parent[key]`, created as `{}` when absent; `E_PROVISION` when present
/// and not an object, so a file with a shape Claude Code never writes is
/// refused rather than overwritten.
pub(crate) fn json_object_entry<'a>(
    parent: &'a mut serde_json::Value,
    key: &str,
) -> Result<&'a mut serde_json::Value, IpcError> {
    let entry = parent
        .as_object_mut()
        .expect("the caller checked the parent is an object")
        .entry(key)
        .or_insert_with(|| serde_json::json!({}));
    if !entry.is_object() {
        return Err(IpcError::new(
            codes::E_PROVISION,
            format!("~/.claude.json: {key:?} is not a JSON object"),
        ));
    }
    Ok(entry)
}

/// The part of `ensure_operator` that reaches outside the database: where
/// the operator's directory actually is on the host, the two files that go
/// into it, and starting the session.
///
/// It is a trait because `new_session` has no exec seam of its own — the
/// live path writes a bearer token into `$HOME` and runs `tmux new-session`,
/// neither of which a unit test may do (and macOS CI has no tmux at all).
/// Everything the idempotence test cares about is store state, so the double
/// in the test module produces that and nothing else.
#[async_trait::async_trait]
pub(crate) trait OperatorHost: Send + Sync {
    /// The operator's working directory as an ABSOLUTE path on the host.
    ///
    /// This is not a formality. `new_session` hands the project's
    /// `base_path` straight to `tmux new-session -c <path>`, which is an
    /// argv element with no shell behind it, so a literal `~` would be taken
    /// as a directory of that name rather than the home directory. The
    /// provisioning helpers expand `~` themselves (`remote_path` /
    /// `expand_home_local`); the session lifecycle does not, so the path
    /// stored on the project row has to be resolved here first.
    ///
    /// `host` is the alias the operator is being homed on
    /// ([`read_operator_host`]); the service decides it, the host side only
    /// acts on it.
    async fn resolve_dir(&self, host: &str) -> Result<String, IpcError>;

    /// Write `files` ([`operator_files`]: paths relative to `dir`) and
    /// [`OPERATOR_MCP_FILE`] under `dir` on `host`.
    async fn write_files(
        &self,
        host: &str,
        dir: &str,
        files: &[(&str, &str)],
        mcp_json: &str,
    ) -> Result<(), IpcError>;

    /// Record `dir` as trusted on `host` and pre-approve the `.mcp.json`
    /// server in it — [`pre_trust_claude_json`] applied read-merge-write,
    /// never truncating a file — in the config of every login Control can
    /// run under there ([`trust_files`]).
    async fn pre_trust(&self, host: &str, dir: &str) -> Result<(), IpcError>;

    /// Start the operator's session on `host` and return its row.
    async fn start_session(
        &self,
        host: &str,
        project_id: i64,
        how: Start,
    ) -> Result<SessionRow, IpcError>;
}

/// How a birth starts Control's session on its home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start {
    /// No session of that name there: an ordinary `new_session`.
    New,
    /// The home still has a session under Control's name: one a start on
    /// another host left behind when this host stopped answering.
    /// `new_session` refuses its name (`E_EXISTS`), so it is relaunched on
    /// the files the birth just wrote, and its conversation there resumes.
    TakeOver,
}

/// PURE: the `(directory, file)` pairs of every Claude config that decides
/// the workspace trust dialog for a session on a host with `profiles`: the
/// host's own `~/.claude.json`, and each login profile's
/// `~/.claude-profiles/<name>/.claude.json`. A session under a profile runs
/// with `CLAUDE_CONFIG_DIR` at its directory (`tmux::PROFILE_LINKS`) and
/// reads that file, not the host's: a birth that trusted only the host's
/// own left Control at the dialog under every other login (2026-11-17,
/// `stuck_kind: trust_prompt` on a Control started under a profile). A name
/// that is not a profile name (`validate::claude_profile`) is left out: it
/// never reaches a path.
pub(crate) fn trust_files(profiles: &[String]) -> Vec<(String, String)> {
    use crate::service::provision::{CLAUDE_DIR, CLAUDE_JSON};
    let mut out = vec![(CLAUDE_DIR.to_string(), CLAUDE_JSON.to_string())];
    for p in profiles {
        if crate::validate::claude_profile(p).is_err() {
            continue;
        }
        let dir = format!("~/.claude-profiles/{p}");
        let file = format!("{dir}/.claude.json");
        if !out.iter().any(|(_, f)| *f == file) {
            out.push((dir, file));
        }
    }
    out
}

/// PURE: the login whose config lives in `config_dir`, a directory from
/// [`trust_files`]: `None` for the host's own, the profile name otherwise.
fn login_of(config_dir: &str) -> Option<&str> {
    config_dir.strip_prefix("~/.claude-profiles/")
}

/// Trust `dir` in one login's Claude config on `host` (a pair from
/// [`trust_files`]): read, merge ([`pre_trust_claude_json`], which keeps
/// everything else in it), back up, write, through
/// [`rewrite_login_config`](crate::service::provision::rewrite_login_config).
/// The parse error fires before any write; the file carries a login (and,
/// the host's own, its bearer token from provisioning), so it is written
/// 0600 and renamed onto the target. The rename happens only while the file
/// still holds what was read: live sessions under that login rewrite it all
/// the time, and an unguarded rename dropped whatever they wrote meanwhile
/// (another folder's trust, a refreshed `oauthAccount`).
async fn pre_trust_file(
    ssh: &dyn crate::ssh::SshExec,
    host: &str,
    config_dir: &str,
    dir: &str,
) -> Result<(), IpcError> {
    crate::service::provision::rewrite_login_config(ssh, host, login_of(config_dir), &|existing| {
        let merged = pre_trust_claude_json(existing, dir)?;
        Ok((merged != existing).then_some(merged))
    })
    .await
    .map(|_| ())
}

/// Trust Control's directory on `host` for the login `profile` before a
/// restart puts it under that login (`operator_account`'s switch): a
/// profile added since the birth has no entry yet. Best-effort, as
/// [`refresh_if_operator`] is: a failed write leaves the dialog for
/// fleet's playbook, and never stops the switch.
pub async fn pre_trust_profile(ssh: &dyn crate::ssh::SshExec, host: &str, profile: &str) {
    let files = trust_files(&[profile.to_string()]);
    let Some((config_dir, _)) = files.get(1) else {
        return;
    };
    let done = match operator_dir_on(host, ssh).await {
        Ok(dir) => pre_trust_file(ssh, host, config_dir, &dir).await,
        Err(e) => Err(e),
    };
    if let Err(e) = done {
        tracing::warn!(
            host,
            profile,
            "[operator] its directory was not trusted for this login: {e}"
        );
    }
}

/// The live host side: the provisioning helpers and the ordinary session
/// lifecycle, on whichever fleet host the operator is homed on.
struct LiveHost {
    store: Arc<Mutex<Store>>,
    ssh: Arc<SshClient>,
    reg: Arc<CancellationRegistry>,
    /// The login the session starts under: `Some(None)` = the host's own,
    /// `Some(Some(p))` = profile `p`, `None` = fleet's choice on the home
    /// it lands on (`operator_account::birth_profile`, control review F7).
    profile: Option<Option<String>>,
}

#[async_trait::async_trait]
impl OperatorHost for LiveHost {
    async fn resolve_dir(&self, host: &str) -> Result<String, IpcError> {
        operator_dir_on(host, self.ssh.as_ref()).await
    }

    async fn write_files(
        &self,
        host: &str,
        dir: &str,
        files: &[(&str, &str)],
        mcp_json: &str,
    ) -> Result<(), IpcError> {
        for (rel, body) in files {
            let path = format!("{dir}/{rel}");
            let parent = path.rsplit_once('/').map_or(dir, |(p, _)| p);
            crate::service::provision::write_host_file(
                self.ssh.as_ref(),
                host,
                parent,
                &path,
                body,
            )
            .await?;
        }
        // `.mcp.json` carries the bearer token, so it goes through the
        // secret path: never in an argv, never a truncated file on a failed
        // write, and 0600 on disk.
        crate::service::provision::write_host_file_secret(
            self.ssh.as_ref(),
            host,
            dir,
            &format!("{dir}/{OPERATOR_MCP_FILE}"),
            mcp_json,
        )
        .await
    }

    async fn pre_trust(&self, host: &str, dir: &str) -> Result<(), IpcError> {
        // The same read → merge (preserve siblings) → back up → write that
        // `provision_one` does on `~/.claude.json` for `mcpServers`, once
        // per login on the host: the session may start under any of them
        // (`birth_profile`), and a later account switch restarts it under
        // another.
        let mut profiles: Vec<String> = {
            let s = lock(&self.store)?;
            s.get_host_row(host)
                .map_err(|e| IpcError::new(codes::E_SQLITE, format!("operator's host: {e}")))?
                .and_then(|h| h.claude_profiles)
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.name)
                .collect()
        };
        // And the one this birth was told to use, known to the host row or not.
        if let Some(Some(p)) = &self.profile {
            profiles.push(p.clone());
        }
        let ssh = self.ssh.as_ref();
        for (i, (config_dir, file)) in trust_files(&profiles).iter().enumerate() {
            let done = pre_trust_file(ssh, host, config_dir, dir).await;
            // The host's own config is the birth's rule (a corrupt one stops
            // it, with no token committed). A profile's is one more login
            // the session might run under: a file fleet cannot merge there
            // leaves that login the dialog, and stops nothing.
            match done {
                Err(e) if i == 0 => return Err(e),
                Err(e) => tracing::warn!(
                    host,
                    file = %file,
                    "[operator] its directory was not trusted for this login: {e}"
                ),
                Ok(()) => {}
            }
        }
        Ok(())
    }

    async fn start_session(
        &self,
        host: &str,
        project_id: i64,
        how: Start,
    ) -> Result<SessionRow, IpcError> {
        // Not the host's default login unless it is the best one there: the
        // login it had on this host, else the signed-in one with the most
        // headroom (control review F7).
        let profile = match &self.profile {
            Some(p) => p.clone(),
            None => crate::service::operator_account::birth_profile(
                &*lock(&self.store)?,
                host,
                crate::store::now_unix(),
            ),
        };
        if how == Start::TakeOver {
            // A login is passed only when it is not the one the row is
            // stored under: a restart that names one is a switch, which a
            // killed row refuses. A login this start was TOLD to use
            // (`self.profile`) is named when it differs, the host's own as
            // `""`: `None` would keep the stored one ([`takeover_login`]).
            let stored = {
                let s = lock(&self.store)?;
                s.get_session(OPERATOR_TMUX_NAME, host)?
                    .and_then(|r| s.session_launch(r.id).ok())
                    .and_then(|(_, _, p)| p)
            };
            return crate::service::sessions::restart_session(
                crate::service::sessions::RestartSessionArgs {
                    host_alias: host.to_string(),
                    name: OPERATOR_TMUX_NAME.to_string(),
                    force: false,
                    profile: takeover_login(self.profile.is_some(), profile, stored),
                    model: None,
                    effort: None,
                },
                &self.store,
                &self.ssh,
            )
            .await;
        }
        // An ordinary work session, which is the whole point: transcript,
        // conversation view, restart and reboot survival all come for free.
        crate::service::sessions::new_session(
            crate::service::sessions::NewSessionArgs {
                host_alias: host.to_string(),
                project_id,
                worktree_id: None,
                name: OPERATOR_TMUX_NAME.to_string(),
                call_id: None,
                resume_claude_session_id: None,
                new_worktree: None,
                base_branch: None,
                kind: Some("work".to_string()),
                start_command: None,
                friendly_name: Some("fleet operator".to_string()),
                model: None,
                effort: None,
                profile,
                agent: None,
                origin: None,
                // Whose the operator's session is (multi-user M1, T5): the
                // hub's own person. The UX agent is fleet acting for whoever
                // runs this hub, and its session has to be readable by them —
                // `unclaimed` would hide the agent's own session from the
                // person it works for. See
                // `crate::service::sessions::hub_personal_owner`.
                over_limit_ok: false,
                owner_person_id: crate::service::sessions::hub_personal_owner(&self.store),
                start_token: None,
                env: None,
            },
            &self.store,
            &self.ssh,
            &self.reg,
        )
        .await
    }
}

/// [`OPERATOR_DIR`] as an ABSOLUTE path on `host` — see
/// [`OperatorHost::resolve_dir`] for why `~` must not reach tmux. Shared by
/// the birth and by `restart_session`, which re-creates the operator's tmux
/// session in this directory when a reboot took the tmux server with it.
pub(crate) async fn operator_dir_on(
    host: &str,
    ssh: &dyn crate::ssh::SshExec,
) -> Result<String, IpcError> {
    if host == OPERATOR_HOST {
        return crate::service::provision::expand_home_local(OPERATOR_DIR);
    }
    // `OPERATOR_DIR` is `~/…`; on a remote host `~` is that host's home,
    // which `remote_home` resolves (and caches) over SSH or the agent.
    let home = ssh.remote_home(host).await?;
    let rest = OPERATOR_DIR.strip_prefix("~/").unwrap_or(OPERATOR_DIR);
    Ok(format!("{home}/{rest}"))
}

/// What the FAB needs to know before it opens a panel.
///
/// Deliberately plain fields, always serialised (no `#[serde(default)]`, no
/// `skip_serializing_if`): a hub-read result must deserialise without serde
/// defaults, so both `Option` fields have to be present on the wire even
/// when `null`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OperatorStatus {
    pub ready: bool,
    pub session: Option<SessionRow>,
    /// `null`, or one of `"absent"`, `"lost"`, `"no_mcp"`, `"token_revoked"`,
    /// `"no_host"` (the operator's host does not exist on this fleet and no
    /// other host can take it), `"host_down"` (the host the operator lives
    /// on — or, never born, would be born on — is unreachable; `fallback`
    /// says whether `ensure_operator` can move it).
    pub blocked: Option<String>,
    /// The host the operator runs (or would run) on — [`read_operator_host`].
    /// The panel names it under `"no_host"`. Defaulted on read so a desktop
    /// paired with a hub from before this field still deserialises its
    /// answer: such a hub only ever homed the operator on `local`.
    #[serde(default = "default_operator_host")]
    pub host: String,
    /// Where `ensure_operator` would start the agent instead, when its home
    /// cannot be used ([`pick_operator_home`]); `null` when it can, or when
    /// no host qualifies. Defaulted on read: a hub from before the field
    /// never moved the operator.
    #[serde(default)]
    pub fallback: Option<String>,
    /// The login Control runs under, its account and usage, and whether it
    /// is at its limit or signed out (control review F7,
    /// `operator_account`). `null` without a session. Defaulted on read: a
    /// hub from before the field does not report it.
    #[serde(default)]
    pub account: Option<crate::service::operator_account::OperatorAccount>,
    /// The host and login a person chose for Control (`operator_login`);
    /// `null` = Automatic. Defaulted on read: a hub from before the field
    /// always chose by itself.
    #[serde(default)]
    pub pinned: Option<crate::service::operator_login::PinnedLogin>,
}

fn default_operator_host() -> String {
    OPERATOR_HOST.to_string()
}

/// Why the agent can or cannot work right now.
///
/// The control-API check comes FIRST, before whether the operator has ever
/// been created — not the other way round. The caller (the FAB) only calls
/// `ensure_operator` in response to `"absent"`, and `ensure_operator` cannot
/// do useful work without the control API: `configured_port` refuses
/// (`E_PROVISION`) whenever the API has never been enabled, since enabling
/// it is what mints the master token in the first place
/// (`src-tauri/src/bootstrap/mcp.rs`). If `absent` were reported while the
/// API is off, the button would call `ensure_operator` and get an opaque
/// `E_PROVISION` back — the exact "panel that apologises" this design
/// exists to avoid. Worse, a desktop where someone merely opened the
/// control-API settings panel once already has a minted token
/// (`src-tauri/src/commands/mcp.rs`) with the API still off; under
/// absent-first `ensure_operator` would then SUCCEED, birthing a session
/// whose `.mcp.json` points at a loopback port nothing is listening on — a
/// toolless agent that looks healthy, which is worse than one that visibly
/// cannot be created. Checking `enabled` first turns both of those into the
/// same actionable `"no_mcp"` answer, and loses nothing: a fleet with the
/// API on and no agent still reports `"absent"`, which is the only case
/// that matters for the button. The control-API check is computed HERE,
/// inside the authoritative backend, rather than from the desktop's
/// `mcp_status` — that command is `LocalOnly`, and a hub's API is always
/// on. Asking the backend that would actually serve the agent is the same
/// question in both modes.
pub fn operator_status(store: &Mutex<Store>) -> Result<OperatorStatus, IpcError> {
    operator_status_with(store, crate::service::hub::local_host_enabled())
}

/// The pure half: `local_enabled` is [`crate::service::hub::local_host_enabled`]
/// in production. Split out because `disable_local_host` is process-global and
/// one-way, so a test can reach the `no_host` branch no other way — the same
/// split [`crate::service::hub::check_local_allowed`] already uses.
pub(crate) fn operator_status_with(
    store: &Mutex<Store>,
    local_enabled: bool,
) -> Result<OperatorStatus, IpcError> {
    let s = lock(store)?;
    let hosts = s
        .list_hosts()
        .map_err(|e| IpcError::new(codes::E_SQLITE, format!("list hosts: {e}")))?;
    let usable = |alias: &str| {
        home_usable(
            hosts.iter().find(|h| h.alias == alias),
            alias,
            local_enabled,
        )
    };
    // A host a person chose is where a birth lands while it can take
    // Control (`ensure_operator_with`), so it is the home reported too.
    let pinned = crate::service::operator_login::pinned(&s);
    let host = pinned
        .as_ref()
        .map(|p| p.host_alias.clone())
        .filter(|h| crate::service::operator_login::may_home(&hosts, h, local_enabled))
        .unwrap_or_else(|| read_operator_host(&s));
    let now = crate::store::now_unix();
    let account_of = |row: &SessionRow| crate::service::operator_account::account_of(&s, row, now);
    let blocked =
        |why: &str, session: Option<SessionRow>, fallback: Option<String>| OperatorStatus {
            ready: false,
            account: session.as_ref().and_then(account_of),
            session,
            blocked: Some(why.to_string()),
            host: host.clone(),
            fallback,
            pinned: pinned.clone(),
        };
    // Where "it is not there" is the answer, say WHY it is not there, and
    // whether a press can help. The operator is born on `host` while that is
    // usable, and on the first usable fallback otherwise
    // ([`pick_operator_home`]) — so `absent` (a press will work) holds
    // whenever ANY host qualifies, and only a fleet with none left says
    // which obstacle it hit: `no_host` when the configured home is not in
    // this fleet at all (`local` on a hub with `hub.local_host=false`, or an
    // alias nobody added), `host_down` when it is there and unreachable.
    // Checked here rather than up front so an operator that is somehow
    // already running still reports `ready` — only the absent answer
    // changes.
    let absent = |session: Option<SessionRow>| {
        let fallback =
            pick_operator_home(&hosts, &host, local_enabled, None).filter(|h| *h != host);
        if usable(&host) || fallback.is_some() {
            blocked("absent", session, fallback)
        } else if operator_host_missing(&s, &host, local_enabled) {
            blocked("no_host", session, None)
        } else {
            blocked("host_down", session, None)
        }
    };

    if !crate::mcp::settings::McpSettings::read(&s)?.enabled {
        return Ok(blocked("no_mcp", None, None));
    }
    let Some(r) = operator_ref(&s) else {
        return Ok(absent(None));
    };
    let row = s
        .get_session(&r.tmux_name, &r.host_alias)
        .map_err(|e| IpcError::new(codes::E_SQLITE, format!("find operator: {e}")))?;
    let Some(row) = row else {
        return Ok(absent(None));
    };
    // The host it lives on is gone or unreachable: the session may well be
    // fine, but nothing can reach it — a prompt goes nowhere, and a restart
    // (the `lost` button) would try the same dead machine. So this is asked
    // before `lost`, and answered with where `ensure_operator` would move
    // it; the panel moves it without asking, because an agent stuck on a
    // machine that is down is exactly what the person cannot fix from it.
    if !usable(&r.host_alias) {
        let fallback = pick_operator_home(&hosts, &host, local_enabled, Some(&r.host_alias));
        return Ok(blocked("host_down", Some(row), fallback));
    }
    if row.lost_at.is_some() {
        return Ok(blocked("lost", Some(row), None));
    }
    // A revoked token is a deliberate act, so nothing re-mints itself — the
    // panel offers a button and the person presses it.
    //
    // An EXPIRED one (`auth.device_token_ttl_days` idle, or
    // `auth.device_token_max_age_days` since birth) is refused by the auth
    // layer exactly as a revoked one is, so it answers the same: otherwise
    // every MCP call Control makes 401s while this still says `ready`, and
    // guard #1 of `ensure_operator` never re-mints. `token_revoked` is the
    // state both clients already offer Replace for. A policy that cannot be
    // read expires nothing here, as it expires nothing in the auth layer
    // on a first request.
    let sha = s.get_setting(SETTING_OPERATOR_TOKEN_SHA).ok().flatten();
    let policy = s.device_token_policy().unwrap_or_default();
    let now = crate::store::now_unix();
    let live = s
        .active_client_tokens()
        .map(|rows| {
            rows.iter().any(|t| {
                Some(&t.token_sha256) == sha.as_ref()
                    && !crate::mcp::auth::device_token_expired(t, &policy, now)
            })
        })
        .unwrap_or(false);
    if !live {
        return Ok(blocked("token_revoked", Some(row), None));
    }
    Ok(OperatorStatus {
        ready: true,
        account: account_of(&row),
        session: Some(row),
        blocked: None,
        host,
        fallback: None,
        pinned,
    })
}

/// PURE (given the store): whether `host` is somewhere the operator could be
/// started. `local` is missing when the process has no local host
/// ([`crate::service::hub::check_local_allowed`]); any other alias is missing
/// when the fleet has no row for it. A store error reads as missing — the
/// button this decides would only fail later otherwise.
fn operator_host_missing(s: &Store, host: &str, local_enabled: bool) -> bool {
    if host == OPERATOR_HOST {
        return crate::service::hub::check_local_allowed(host, local_enabled).is_err();
    }
    !matches!(s.get_host_row(host), Ok(Some(_)))
}

/// Make sure the operator session exists, and return its row.
///
/// Idempotent by design — this runs on every press of the FAB. When a live
/// session is already recorded it is a pair of store reads and nothing else.
/// Birth is lazy for exactly this reason: an agent you never open costs
/// nothing.
///
/// Idempotent CONCURRENTLY as well as sequentially: overlapping calls are
/// serialised by [`operator_birth_lock`], which is what makes a double-click
/// on the button harmless rather than the way the agent loses its identity.
pub async fn ensure_operator(
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<SshClient>,
    reg: &Arc<CancellationRegistry>,
) -> Result<SessionRow, IpcError> {
    let host = LiveHost {
        store: Arc::clone(store),
        ssh: Arc::clone(ssh),
        reg: Arc::clone(reg),
        profile: None,
    };
    ensure_operator_on(store, &host).await
}

/// Where a birth should land, beyond [`ensure_operator_on`]'s own rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BirthPlan {
    /// Born here when it is usable, before the configured home.
    pub prefer: Option<String>,
    /// A live operator on this host is left (treated as stranded): a move
    /// off a host that still answers (control review F7, its login spent).
    pub leave: Option<String>,
    /// A person's choice or the automatic switch named `prefer` (and the
    /// login with it, [`LiveHost::profile`]): no fallback. An unusable
    /// `prefer` is refused (`E_INVALID_STATE`) before anything is changed,
    /// and a live Control that is not on `leave` (another birth moved it
    /// meanwhile) is `E_CONFLICT`, never returned as this move's row
    /// (reviews w24-2, w21-6, w26-1).
    pub strict: bool,
}

/// Start Control on `host` under `profile` (`None` = the host's own),
/// leaving its live session on `from`: the operator move, for a Control
/// whose account ran out with no other login on its host
/// (`operator_account`). The session left behind is ended once the new one
/// runs; its token was revoked by the birth.
pub async fn move_operator_to(
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<SshClient>,
    host: &str,
    profile: Option<&str>,
    from: &str,
) -> Result<SessionRow, IpcError> {
    let old = {
        let s = lock(store)?;
        operator_ref(&s).filter(|r| r.host_alias == from)
    };
    let live = LiveHost {
        store: Arc::clone(store),
        ssh: Arc::clone(ssh),
        reg: CancellationRegistry::new(),
        profile: Some(profile.map(str::to_string)),
    };
    let plan = BirthPlan {
        prefer: Some(host.to_string()),
        leave: Some(from.to_string()),
        strict: true,
    };
    let row = ensure_operator_with(store, &live, &plan).await?;
    if let Some(old) = old.filter(|o| o.host_alias != row.host_alias) {
        let ended = crate::service::sessions::kill_session(
            crate::service::sessions::KillSessionArgs {
                host_alias: old.host_alias.clone(),
                name: old.tmux_name.clone(),
                force: false,
            },
            store,
            ssh,
        )
        .await;
        if let Err(e) = ended {
            tracing::warn!(host = %old.host_alias, error = %e.message, "[operator] the session left behind was not ended");
        }
    }
    Ok(row)
}

/// PURE: the `profile` a take-over of Control's stored row passes to
/// `restart_session`, where `None` keeps the stored login and `""` is the
/// host's own. `chosen` is the login the start wants (`None` = the host's
/// own), `stored` the one the row has. A login the caller named
/// (`explicit`: a person's choice, the automatic move) is passed whenever
/// it differs, so "the host's own" over a stored profile is a switch and
/// not a silent keep (reviews w01-4, w12-2). Fleet's own pick at a birth
/// names only a profile: its `None` also means "no candidate here", which
/// must not switch a killed row.
pub(crate) fn takeover_login(
    explicit: bool,
    chosen: Option<String>,
    stored: Option<String>,
) -> Option<String> {
    match (chosen, stored) {
        (None, Some(_)) if explicit => Some(String::new()),
        (Some(p), stored) if stored.as_ref() != Some(&p) => Some(p),
        _ => None,
    }
}

type BirthLocks = Mutex<std::collections::HashMap<usize, Arc<tokio::sync::Mutex<()>>>>;

/// Wait for a birth in flight to finish (take and release
/// [`operator_birth_lock`]), so what is read next names the Control it
/// started: a person's choice made mid-birth is not stored as "its next
/// birth lands there" while the birth lands elsewhere (review w26-1).
pub(crate) async fn wait_for_birth(store: &Mutex<Store>) -> Result<(), IpcError> {
    let birth = operator_birth_lock(store)?;
    drop(birth.lock().await);
    Ok(())
}

/// The one-birth-at-a-time lock for a store, created on first use.
///
/// [`ensure_operator_on`] mints a token, revokes the previous `ux-agent` row
/// and hands the secret to the host across several store guards and three
/// `.await`s. Two callers interleaving there — an ordinary double-click on
/// the FAB, or the desktop and a phone pressing at once — each revoke the
/// other's token. The store block and the `.mcp.json` write are separately
/// ordered, so whichever store block commits last decides what the database
/// vouches for while whichever `write_files` lands last decides what the
/// host holds. When those disagree, every MCP call the agent makes 401s
/// while `operator_status` still answers `ready` (the sha it compares is the
/// live row's) — and guard #1 short-circuits every later press, so nothing
/// re-mints. The only way out is killing the session by hand.
///
/// **Why an async mutex and not a `MoveClaim`-style refusal.** A claim would
/// close the hole, but it would hand the second press an `E_INVALID_STATE`
/// for doing nothing wrong, and the panel renders a failed `ensure_operator`
/// as `absent` — a button that says "the agent is not running" because you
/// pressed it twice. Waiting closes the hole AND keeps the promise this
/// function's own doc comment makes: the second caller runs guard #1 after
/// the first has finished, finds the session it just created, and returns
/// that row. The idempotence becomes true concurrently, not only
/// sequentially. The wait is bounded by the birth itself, which is already
/// what the caller is waiting for.
///
/// Keyed by store address, like `move_session`'s `moves_in_flight`: one
/// store per app, and the address keeps parallel tests on separate in-memory
/// stores from serialising against each other. The map holds one `Arc` per
/// store ever seen — a few bytes, bounded by the number of stores the
/// process creates.
fn operator_birth_lock(store: &Mutex<Store>) -> Result<Arc<tokio::sync::Mutex<()>>, IpcError> {
    static LOCKS: std::sync::OnceLock<BirthLocks> = std::sync::OnceLock::new();
    let map = LOCKS.get_or_init(Default::default);
    let mut g = map.lock().map_err(|_| IpcError::lock())?;
    Ok(Arc::clone(
        g.entry(store as *const Mutex<Store> as usize).or_default(),
    ))
}

/// [`ensure_operator`] with the host side injected. The store guard is taken
/// in short scoped blocks below and dropped before every `.await`:
/// this function interleaves database work with SSH and tmux work, and
/// holding the mutex across either would block every other command in the
/// app for the length of a network round trip.
pub(crate) async fn ensure_operator_on(
    store: &Arc<Mutex<Store>>,
    host: &dyn OperatorHost,
) -> Result<SessionRow, IpcError> {
    ensure_operator_with(store, host, &BirthPlan::default()).await
}

/// [`ensure_operator_on`] with a [`BirthPlan`].
pub(crate) async fn ensure_operator_with(
    store: &Arc<Mutex<Store>>,
    host: &dyn OperatorHost,
    plan: &BirthPlan,
) -> Result<SessionRow, IpcError> {
    // 0. One birth at a time. Everything below — guard #1 included — runs
    //    inside this, so a second press that arrives mid-birth waits and
    //    then finds the session the first one created. See
    //    [`operator_birth_lock`].
    let birth = operator_birth_lock(store)?;
    let _birth = birth.lock().await;

    // 1. Already alive, on a host that can be reached? Then there is
    //    nothing to do. (guard #1) Alive on a host that cannot — down,
    //    removed, hidden — is "stranded": the agent is born again elsewhere
    //    and the stranded host is kept out of the choice below. The old
    //    session is left exactly where it is (its host cannot be reached to
    //    end it); step 5 revokes its token, and once its host is back it is
    //    an ordinary `fleet-operator` session the person can kill.
    let local_enabled = crate::service::hub::local_host_enabled();
    // `held_on`: the host of the recorded session while a process may still
    // hold the token there: the session is live, or its host is stranded
    // (it cannot be seen, so it may still run). Its `.mcp.json` is where the
    // live token is (step 6 reads this). A lost session on a reachable host
    // holds nothing, so a failed start gives it no token back.
    let mut held_on = None;
    let mut in_org: Option<String> = None;
    let stranded = {
        let s = lock(store)?;
        let mut stranded = None;
        if let Some(r) = operator_ref(&s) {
            if let Some(row) = s
                .get_session(&r.tmux_name, &r.host_alias)
                .map_err(|e| IpcError::new(codes::E_SQLITE, format!("find operator: {e}")))?
            {
                let host_row = s
                    .get_host_row(&r.host_alias)
                    .map_err(|e| IpcError::new(codes::E_SQLITE, format!("operator's host: {e}")))?;
                // Judged by the birth rule: a host since filed under an org
                // strands its Control too, or the fleet-wide token in its
                // `.mcp.json` stays where that org's people can read it
                // (review w47-1). It is reachable, so its token is not given
                // back on a failed birth either: there, a Control that answers
                // 401 is the safe outcome.
                in_org = host_row.as_ref().and_then(|h| h.org_id).map(|id| {
                    s.get_org(id)
                        .ok()
                        .flatten()
                        .map_or_else(|| id.to_string(), |o| o.name)
                });
                let usable = home_usable(host_row.as_ref(), &r.host_alias, local_enabled)
                    && in_org.is_none();
                if (row.lost_at.is_none() || !usable) && in_org.is_none() {
                    held_on = Some(r.host_alias.clone());
                }
                if !usable || plan.leave.as_deref() == Some(r.host_alias.as_str()) {
                    stranded = Some(r.host_alias);
                } else if row.lost_at.is_none() {
                    if plan.strict {
                        return Err(IpcError::new(
                            codes::E_CONFLICT,
                            format!(
                                "Control was moved to {} meanwhile; choose again",
                                row.host_alias
                            ),
                        ));
                    }
                    return Ok(row);
                }
            }
        }
        stranded
    };

    // 2. The home and the endpoint, BEFORE anything is mutated anywhere.
    //    (guard #2) `configured_port` refuses when the control API has never
    //    been enabled, and that refusal has to be the first thing that can
    //    happen: with it below the token work, every press on such a fleet
    //    would revoke the live token, insert an undeliverable replacement
    //    and record its hash, and only then fail. The same goes for a home
    //    this fleet does not have (`E_NOTFOUND`, naming it). The control API
    //    is NOT enabled here: that is the user's decision, not something to
    //    do behind their back.
    //
    //    The endpoint is loopback for `local` — the operator then runs on the
    //    machine that serves the API, and loopback needs no proxy, DNS or
    //    allowlist — and otherwise what every provisioned host is handed
    //    (`HubBase::read`): the hub's public URL, or on a desktop the reverse
    //    tunnel's loopback end, which is the same `127.0.0.1:<port>` seen
    //    from that host.
    //
    //    The home is the configured one while it is usable, and otherwise the
    //    first host that can take the agent ([`pick_operator_home`]) — a
    //    fleet whose configured home is down keeps its agent. Only when no
    //    host qualifies is the birth refused, naming the obstacle.
    let (home, endpoint) = {
        let s = lock(store)?;
        let hosts = s
            .list_hosts()
            .map_err(|e| IpcError::new(codes::E_SQLITE, format!("list hosts: {e}")))?;
        let preferred = plan
            .prefer
            .clone()
            .filter(|p| {
                Some(p.as_str()) != stranded.as_deref()
                    && home_usable(hosts.iter().find(|h| h.alias == *p), p, local_enabled)
            })
            // A host a person chose for Control (`operator_login`), while
            // it can take it; else the configured home.
            .or_else(|| {
                // Held to the rule that admitted the pin (`may_home`): a
                // host since filed under an org is not preferred, or
                // Control's fleet-wide token would land on a machine an
                // org's people own (review w15-2).
                crate::service::operator_login::pinned(&s)
                    .map(|p| p.host_alias)
                    .filter(|p| {
                        Some(p.as_str()) != stranded.as_deref()
                            && crate::service::operator_login::may_home(&hosts, p, local_enabled)
                    })
            })
            .unwrap_or_else(|| read_operator_host(&s));
        let picked = pick_operator_home(&hosts, &preferred, local_enabled, stranded.as_deref());
        // A strict plan names its host: anything else, no home at all
        // included, is this one refusal. `E_INVALID_STATE`, as
        // `operator_login::set_with`'s own checks of the same rule: both
        // clients then show this sentence, not a fixed "the host is
        // offline" (review w48-3).
        if let Some(want) = plan
            .prefer
            .as_deref()
            .filter(|w| plan.strict && picked.as_deref() != Some(*w))
        {
            return Err(IpcError::new(
                codes::E_INVALID_STATE,
                format!(
                    "Control cannot be started on {want} now: the host must be reachable, \
                     in no org, with claude installed. Nothing was changed"
                ),
            ));
        }
        let Some(home) = picked else {
            return Err(if let (Some(on), Some(org)) = (&stranded, &in_org) {
                IpcError::new(
                    codes::E_HOST_OFFLINE,
                    format!(
                        "Control's host {on} is now in org {org}, and no other host can \
                         run it (one needs to be reachable, in no org, with claude \
                         installed); its token was not moved"
                    ),
                )
            } else if let Some(down) = &stranded {
                IpcError::new(
                    codes::E_HOST_OFFLINE,
                    format!(
                        "the operator's host {down} is unreachable and no other host can \
                         run it (one needs to be reachable, in no org, with claude \
                         installed); it comes back when {down} does"
                    ),
                )
            } else if operator_host_missing(&s, &preferred, local_enabled) {
                IpcError::new(
                    codes::E_NOTFOUND,
                    format!(
                        "the operator's host {preferred} is not in this fleet \
                         ({SETTING_OPERATOR_HOST}) and no other host can run it; add \
                         it, or point the operator at another host with \
                         `fleet-hub serve --operator-host <alias>`"
                    ),
                )
            } else {
                IpcError::new(
                    codes::E_HOST_OFFLINE,
                    format!(
                        "the operator's host {preferred} is unreachable and no other \
                         host can run it (one needs to be reachable, in no org, with \
                         claude installed)"
                    ),
                )
            });
        };
        if home != preferred || stranded.is_some() {
            tracing::warn!(
                preferred = %preferred,
                stranded = stranded.as_deref().unwrap_or(""),
                home = %home,
                "the UX agent's operator is being started away from its usual host"
            );
        }
        let endpoint = if home == OPERATOR_HOST {
            format!(
                "http://127.0.0.1:{}/mcp",
                crate::mcp::settings::configured_port(&s)?
            )
        } else {
            crate::service::hub::HubBase::read(&s)?.mcp_url()
        };
        (home, endpoint)
    };

    // The absolute directory has to be known before the project row is
    // written, because `base_path` is what the session's pane starts in —
    // see [`OperatorHost::resolve_dir`].
    let dir = host.resolve_dir(&home).await?;

    // 3. The project row, and a token that is NOT yet persisted. (#3)
    //    Only the hash is ever stored; the plaintext lives in the operator's
    //    `.mcp.json` on the host and nowhere else.
    let (project_id, token) = {
        let s = lock(store)?;
        let project_id = s
            .upsert_system_project(OPERATOR_OWNER, OPERATOR_REPO, &dir)
            .map_err(|e| IpcError::new(codes::E_SQLITE, format!("operator project row: {e}")))?;
        (project_id, crate::mcp::generate_token())
    };

    // 4. The files on the host FIRST, the token committed only once the host
    //    really has it. This is `provision::resolve_host_token` /
    //    `commit_host_token`'s rule — "a failed provision never strands a
    //    host on a token it never received" — and this is the only other
    //    place in the codebase that hands a host a secret. The old order
    //    (commit, then deliver) self-healed only because guard #1
    //    short-circuits on a LIVE recorded session and a failed birth
    //    records none; that is a property of a guard twenty lines away, not
    //    of this step, and it is the same weakness the birth lock above
    //    closes against a race.
    let files = operator_files();
    let files: Vec<(&str, &str)> = files.iter().map(|(p, b)| (p.as_str(), *b)).collect();
    host.write_files(&home, &dir, &files, &mcp_json(&endpoint, &token))
        .await?;
    //    And the answer to the trust dialog Claude Code would otherwise stop
    //    at when it starts in that directory — part of delivering the
    //    files, and under the same rule: if the host's `~/.claude.json`
    //    cannot be merged the birth stops here, with no token committed and
    //    no session started to sit at the prompt. See
    //    [`pre_trust_claude_json`].
    host.pre_trust(&home, &dir).await?;

    // 5. Commit the token. (guard #4) `displaced` is the live token this
    //    revokes, when there was one: step 6 gives it back if it must.
    let displaced = {
        let s = lock(store)?;
        let sha = crate::mcp::auth::sha256_hex(&token);
        // A previous token by this name may still be live (the running
        // Control's on a move, a half-finished birth, or a session that was
        // lost). Revoke it rather than colliding on the partial unique index
        // over live `client_tokens(name)`. `E_NOTFOUND` here just means
        // there was none.
        let displaced = s.revoke_client_token(OPERATOR_CLIENT_NAME).ok();
        // Everything after the revoke either lands or gives the revoked
        // token back: a failure here (SQLite busy, locked) returned through
        // `?` with the running Control's token revoked and nothing started
        // to use the new one, the "401 while ready" state step 6 guards
        // against. Nothing has started yet, so the token goes back
        // whichever host the recorded session is on.
        let committed = commit_operator_token(&s, &sha);
        if let Err(e) = committed {
            drop(s);
            match &displaced {
                Some(row) => give_back_token(store, row.id),
                None => {
                    if let Ok(s) = lock(store) {
                        let _ = s.revoke_client_token(OPERATOR_CLIENT_NAME);
                    }
                }
            }
            return Err(e);
        }
        displaced.map(|row| row.id)
    };

    // 6. The session itself. A session under Control's name already on the
    //    home is taken over, not refused ([`Start::TakeOver`]).
    //
    //    When it does not start and the recorded session is on ANOTHER
    //    host, that session still holds the token step 5 revoked, in a
    //    `.mcp.json` this birth never touched, and it is still the recorded
    //    one: the token goes back to it. Otherwise a move that fails takes
    //    the running Control's token with it: every call it makes answers
    //    401 while `operator_status` says `ready` (the hash it compares is
    //    the new row's) and guard #1 stops every later press (2026-11-17,
    //    nine failed moves in four hours). On the SAME host there is
    //    nothing to give back: step 4 replaced that file, so the new token
    //    is the one the host holds, and it stays.
    let how = {
        let s = lock(store)?;
        match s.get_session(OPERATOR_TMUX_NAME, &home)? {
            Some(_) => Start::TakeOver,
            None => Start::New,
        }
    };
    let elsewhere = held_on.as_deref().is_some_and(|h| h != home);
    let give_back = |e: IpcError| {
        if let Some(id) = displaced.filter(|_| elsewhere) {
            give_back_token(store, id);
        }
        e
    };
    let row = host
        .start_session(&home, project_id, how)
        .await
        .map_err(give_back)?;

    // 7. Record where it lives, so the self-guard and the next press can
    //    find it. (guard #5) A failure here leaves the reference on the
    //    old session, which guard #1 then finds alive: so that one keeps
    //    its token too, as on a start that failed, and the new session is
    //    the orphan.
    lock(store)
        .and_then(|s| {
            set_operator_ref(
                &s,
                &OperatorRef {
                    host_alias: row.host_alias.clone(),
                    tmux_name: row.tmux_name.clone(),
                },
            )
        })
        .map_err(give_back)?;
    Ok(row)
}

/// Step 5 of [`ensure_operator_with`] after the revoke: the new token's
/// row, its binding to the hub's owner, and its recorded hash. The caller
/// gives the revoked token back when this fails.
fn commit_operator_token(s: &Store, sha: &str) -> Result<(), IpcError> {
    s.insert_client_token(OPERATOR_CLIENT_NAME, sha, "full")?;
    // The token is the hub owner's, as the session started in step 6 is
    // (`hub_personal_owner`). A client with no person gets a REFUSING
    // `view_scope` — the agent would see no session, its own included.
    // A hub that cannot say whose it is leaves the token unbound, the
    // same fail-closed rule that leaves the session `unclaimed`; the
    // agent then sees nothing until the hub has an owner, which is what
    // the master token sees on such a hub too. Migration 195 heals a
    // token minted before this. The binding gives the owner's REACH,
    // never the owner's trust or catalog role: `auth::apply_realm`,
    // `Caller::is_trusted_client` and `LIVE_GRANT_ELIGIBLE` all leave
    // this token out.
    match s.personal_owner_id()? {
        Some(owner) => {
            s.set_client_person(OPERATOR_CLIENT_NAME, Some(owner))?;
        }
        None => tracing::warn!(
            "the hub has no personal owner; the operator's token is left \
             unbound and will see no sessions"
        ),
    }
    s.set_setting(SETTING_OPERATOR_TOKEN_SHA, sha)
        .map_err(|e| IpcError::new(codes::E_SQLITE, format!("record the operator token: {e}")))?;
    Ok(())
}

/// Make the token a birth revoked live again, and the one it committed
/// revoked: the birth's session did not start
/// ([`ensure_operator_with`], step 6). A failure is logged, not returned:
/// the caller is already answering with the error that matters, and the
/// state it leaves is the one a failed birth always left before this.
fn give_back_token(store: &Mutex<Store>, displaced: i64) {
    let done = lock(store).and_then(|s| {
        let row = s.reinstate_client_token(OPERATOR_CLIENT_NAME, displaced)?;
        s.set_setting(SETTING_OPERATOR_TOKEN_SHA, &row.token_sha256)
            .map_err(|e| IpcError::new(codes::E_SQLITE, format!("record the operator token: {e}")))
    });
    match done {
        Ok(()) => {
            tracing::info!("[operator] its session did not start; the running one keeps its token")
        }
        Err(e) => tracing::warn!(
            error = %e.message,
            "[operator] its session did not start, and the running one's token was not given back"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_reference_round_trips_and_a_malformed_one_is_no_reference() {
        let r = OperatorRef {
            host_alias: "mefistos".into(),
            tmux_name: "fleet-operator".into(),
        };
        assert_eq!(format_ref(&r), "mefistos/fleet-operator");
        assert_eq!(parse_ref("mefistos/fleet-operator"), Some(r));
        // A tmux name may not contain '/', so the first separator is the only
        // one — but a value with no separator, or an empty half, is not a
        // reference and must not resolve to one.
        assert_eq!(parse_ref("mefistos"), None);
        assert_eq!(parse_ref("/fleet-operator"), None);
        assert_eq!(parse_ref("mefistos/"), None);
        assert_eq!(parse_ref(""), None);
    }

    #[test]
    fn an_unrecorded_operator_guards_nothing() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(operator_ref(&s), None);
        refuse_if_operator(&s, "local", "anything", "kill_session")
            .expect("with no operator recorded, nothing is refused");
    }

    #[test]
    fn the_operator_refuses_to_be_acted_on_and_its_neighbours_do_not() {
        let s = Store::open_in_memory().unwrap();
        let r = OperatorRef {
            host_alias: "local".into(),
            tmux_name: "fleet-operator".into(),
        };
        set_operator_ref(&s, &r).unwrap();
        assert_eq!(operator_ref(&s), Some(r));

        let err = refuse_if_operator(&s, "local", "fleet-operator", "kill_session")
            .expect_err("the operator must refuse to be killed");
        assert_eq!(err.code, crate::ipc_error::codes::E_FORBIDDEN);
        assert!(
            err.message.contains("kill_session"),
            "the refusal names what was attempted: {}",
            err.message
        );

        // Same name on another host, and another name on the same host, are
        // ordinary sessions.
        refuse_if_operator(&s, "mefistos", "fleet-operator", "kill_session").unwrap();
        refuse_if_operator(&s, "local", "blue-sirius", "kill_session").unwrap();
    }

    /// Control's commands (redesign 9.6) are project commands of the
    /// operator's directory, each with the description the menu shows, and
    /// the menu lists exactly these names.
    #[test]
    fn control_commands_are_mirrored_in_the_menu() {
        let files = operator_files();
        let ts = crate::repo_files::read("src/lib/control_commands.ts");
        for (name, body) in CONTROL_COMMANDS {
            let path = control_command_path(name);
            assert!(files.iter().any(|(p, _)| *p == path), "{path} is written");
            let front = body
                .strip_prefix("---\n")
                .and_then(|b| b.split_once("\n---\n"))
                .map(|(f, _)| f)
                .expect("a command opens with front matter");
            let desc = front
                .lines()
                .find_map(|l| l.strip_prefix("description: "))
                .expect("a description");
            assert!(body.contains("$ARGUMENTS"), "/{name} takes its argument");
            assert!(
                ts.contains(&format!("name: '{name}', description: '{desc}'")),
                "src/lib/control_commands.ts lists /{name} as {desc:?}"
            );
        }
        assert_eq!(
            ts.matches("name: '").count(),
            CONTROL_COMMANDS.len(),
            "the menu lists no command the operator lacks"
        );
    }

    /// The brainstorming skill is a project skill of the operator's
    /// directory: Claude Code finds it by the directory name, so the
    /// frontmatter's `name` must be that name, and the standing
    /// instructions must point at it by the same name.
    #[test]
    fn the_brainstorm_skill_is_named_where_claude_code_looks_for_it() {
        let (path, body) = operator_files()
            .into_iter()
            .find(|(p, _)| p == BRAINSTORM_SKILL_PATH)
            .expect("the skill is one of the operator's files");
        let dir_name = path
            .strip_suffix("/SKILL.md")
            .and_then(|d| d.rsplit_once('/'))
            .map(|(_, n)| n)
            .expect(".claude/skills/<name>/SKILL.md");
        let front = body
            .strip_prefix("---\n")
            .and_then(|b| b.split_once("\n---\n"))
            .map(|(f, _)| f)
            .expect("the skill opens with YAML frontmatter");
        assert!(
            front.lines().any(|l| l == format!("name: {dir_name}")),
            "frontmatter name must be {dir_name}: {front}"
        );
        let desc = front
            .lines()
            .find_map(|l| l.strip_prefix("description: "))
            .expect("a description, which is what makes Claude pick the skill");
        assert!(
            desc.chars().count() <= 1024,
            "a skill description is capped"
        );
        assert!(
            claude_md().contains(&format!("`{dir_name}`")),
            "CLAUDE.md names the skill"
        );
    }

    #[test]
    fn the_mcp_file_points_at_the_endpoint_and_carries_the_token() {
        let j = mcp_json("http://127.0.0.1:4180/mcp", "deadbeef");
        let v: serde_json::Value = serde_json::from_str(&j).expect("valid JSON");
        let srv = &v["mcpServers"]["claude-fleet"];
        assert_eq!(srv["type"], "http");
        assert_eq!(srv["url"], "http://127.0.0.1:4180/mcp");
        assert_eq!(srv["headers"]["Authorization"], "Bearer deadbeef");
    }

    // ---------------------------------------------- the pre-trust merge

    /// A fresh host has no `~/.claude.json` at all: the merge creates the
    /// project entry exactly as Claude Code would record it after the user
    /// answered the trust dialog, and pre-approves the `.mcp.json` server.
    #[test]
    fn pre_trust_marks_the_directory_trusted_in_an_empty_file() {
        let out = pre_trust_claude_json("", "/home/op/.claude-fleet/operator").unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
        let p = &v["projects"]["/home/op/.claude-fleet/operator"];
        assert_eq!(p["hasTrustDialogAccepted"], true);
        assert_eq!(
            p["enabledMcpjsonServers"],
            serde_json::json!(["claude-fleet"]),
            "the operator's own server is the only one pre-approved"
        );
    }

    /// The file on a real host carries the account, the fleet MCP entry
    /// from provisioning and hundreds of other projects: all of it survives,
    /// a second run changes nothing, and an approval the user already made
    /// in that entry is kept next to ours.
    #[test]
    fn pre_trust_preserves_siblings_and_is_idempotent() {
        let existing = r#"{
  "oauthAccount": { "emailAddress": "op@example.com" },
  "mcpServers": { "claude-fleet": { "type": "http", "url": "http://h/mcp" } },
  "projects": {
    "/home/op/other": { "hasTrustDialogAccepted": false, "allowedTools": ["Bash"] },
    "/home/op/.claude-fleet/operator": {
      "hasTrustDialogAccepted": false,
      "enabledMcpjsonServers": ["theirs"],
      "allowedTools": ["Read"]
    }
  }
}"#;
        let dir = "/home/op/.claude-fleet/operator";
        let once = pre_trust_claude_json(existing, dir).unwrap();
        let v: serde_json::Value = serde_json::from_str(&once).unwrap();
        assert_eq!(v["oauthAccount"]["emailAddress"], "op@example.com");
        assert_eq!(v["mcpServers"]["claude-fleet"]["url"], "http://h/mcp");
        assert_eq!(
            v["projects"]["/home/op/other"]["hasTrustDialogAccepted"],
            false
        );
        assert_eq!(
            v["projects"]["/home/op/other"]["allowedTools"],
            serde_json::json!(["Bash"])
        );
        let p = &v["projects"][dir];
        assert_eq!(p["hasTrustDialogAccepted"], true);
        assert_eq!(p["allowedTools"], serde_json::json!(["Read"]));
        assert_eq!(
            p["enabledMcpjsonServers"],
            serde_json::json!(["theirs", "claude-fleet"])
        );

        let twice = pre_trust_claude_json(&once, dir).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&twice).unwrap();
        assert_eq!(
            v2, v,
            "a second run is a no-op, the server is not listed twice"
        );
    }

    /// A malformed file is refused BEFORE anything is written, the same rule
    /// `provision::merge_mcp_entry` applies to the same file.
    #[test]
    fn pre_trust_refuses_a_file_it_cannot_parse() {
        assert_eq!(
            pre_trust_claude_json("not json", "/d").unwrap_err().code,
            codes::E_PROVISION
        );
        assert_eq!(
            pre_trust_claude_json("[]", "/d").unwrap_err().code,
            codes::E_PROVISION
        );
        assert_eq!(
            pre_trust_claude_json(r#"{"projects": []}"#, "/d")
                .unwrap_err()
                .code,
            codes::E_PROVISION
        );
        assert_eq!(
            pre_trust_claude_json(
                r#"{"projects": {"/d": {"enabledMcpjsonServers": "x"}}}"#,
                "/d"
            )
            .unwrap_err()
            .code,
            codes::E_PROVISION
        );
    }

    #[test]
    fn the_operating_instructions_state_the_two_rules_that_matter() {
        let md = claude_md();
        assert!(
            md.contains("propose") || md.contains("confirm"),
            "the operator must be told destructive work is confirmed, not assumed"
        );
        assert!(
            md.contains("not a repository") || md.contains("do not write code"),
            "the operator must be told its directory is not a place to write code"
        );
    }

    /// The operator feed (`service::operator_feed`): the operator is told
    /// what a `[fleet events]` digest is, that it is not the person, and
    /// that it asks for no reply.
    #[test]
    fn the_operating_instructions_explain_fleet_events() {
        let md = claude_md();
        for needle in [
            "**Fleet events.**",
            crate::service::operator_feed::DIGEST_MARK,
            "not the person",
            "never asks for a reply",
        ] {
            assert!(md.contains(needle), "missing {needle:?}");
        }
    }

    /// Work graph M9 follow-up: "tidy up done tickets" is an operator
    /// command, and its instructions keep M7's safe path.
    #[test]
    fn the_operating_instructions_say_how_to_tidy_up_done_tickets() {
        let md = claude_md();
        for needle in [
            "action `tidy`",
            "`tidy_apply`",
            "never turn a safe kill into a kill",
        ] {
            assert!(md.contains(needle), "missing {needle:?}");
        }
    }

    // ------------------------------------------------------- ensure_operator

    /// The triple every `ensure_operator` test needs: a store with the
    /// `local` host row and a master token (without one `configured_port`
    /// refuses), plus the ssh client and cancellation registry the real
    /// entry point takes.
    fn fixture() -> (
        Arc<Mutex<Store>>,
        Arc<crate::ssh::SshClient>,
        Arc<crate::cancel::CancellationRegistry>,
    ) {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host(OPERATOR_HOST).unwrap();
        s.set_setting(crate::mcp::SETTING_TOKEN, "master-token")
            .unwrap();
        (
            Arc::new(Mutex::new(s)),
            Arc::new(crate::ssh::SshClient::new()),
            crate::cancel::CancellationRegistry::new(),
        )
    }

    /// The host side, faked. The real one writes a bearer token into `$HOME`
    /// and starts a tmux session; neither belongs in a unit test, and macOS
    /// CI has no tmux at all. Everything the test asserts on — the project
    /// row, the token row, the recorded reference, the returned session — is
    /// store state, which this double produces exactly as the live one does.
    struct FakeHost {
        store: Arc<Mutex<Store>>,
        dir: String,
        files: std::sync::Mutex<Vec<(String, String)>>,
        starts: std::sync::atomic::AtomicUsize,
        /// How many of those starts took over a session already there.
        takeovers: std::sync::atomic::AtomicUsize,
        /// The host's `~/.claude.json` as it is on disk: what `pre_trust`
        /// reads, and what it leaves behind.
        claude_json: std::sync::Mutex<String>,
    }

    impl FakeHost {
        fn new(store: &Arc<Mutex<Store>>) -> Self {
            Self {
                store: Arc::clone(store),
                dir: "/tmp/fleet-operator-test".to_string(),
                files: std::sync::Mutex::new(Vec::new()),
                starts: std::sync::atomic::AtomicUsize::new(0),
                takeovers: std::sync::atomic::AtomicUsize::new(0),
                claude_json: std::sync::Mutex::new(String::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl OperatorHost for FakeHost {
        async fn resolve_dir(&self, _host: &str) -> Result<String, IpcError> {
            Ok(self.dir.clone())
        }
        async fn write_files(
            &self,
            host: &str,
            dir: &str,
            files: &[(&str, &str)],
            mcp_json: &str,
        ) -> Result<(), IpcError> {
            let mut f = self.files.lock().unwrap();
            for (rel, body) in files {
                f.push((format!("{host}:{dir}/{rel}"), body.to_string()));
            }
            f.push((
                format!("{host}:{dir}/{OPERATOR_MCP_FILE}"),
                mcp_json.to_string(),
            ));
            Ok(())
        }
        async fn pre_trust(&self, host: &str, dir: &str) -> Result<(), IpcError> {
            let mut on_disk = self.claude_json.lock().unwrap();
            let merged = pre_trust_claude_json(&on_disk, dir)?;
            *on_disk = merged.clone();
            self.files
                .lock()
                .unwrap()
                .push((format!("{host}:~/.claude.json"), merged));
            Ok(())
        }
        async fn start_session(
            &self,
            host: &str,
            project_id: i64,
            how: Start,
        ) -> Result<SessionRow, IpcError> {
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if how == Start::TakeOver {
                self.takeovers
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let s = lock(&self.store)?;
            s.upsert_session(
                OPERATOR_TMUX_NAME,
                host,
                Some(project_id),
                None,
                1,
                1,
                "running",
                None,
            )
            .map_err(|e| IpcError::new(codes::E_SQLITE, e.to_string()))?;
            Ok(s.get_session(OPERATOR_TMUX_NAME, host)
                .unwrap()
                .expect("the fake host just wrote this row"))
        }
    }

    /// The `~/.claude.json` the fake host was left with, as JSON.
    fn written_claude_json(host: &FakeHost) -> serde_json::Value {
        let files = host.files.lock().unwrap();
        let (_, body) = files
            .iter()
            .find(|(p, _)| p.ends_with(":~/.claude.json"))
            .expect("the birth wrote the host's ~/.claude.json");
        serde_json::from_str(body).expect("valid JSON")
    }

    /// The `.mcp.json` the fake host was handed, as JSON.
    fn written_mcp_json(host: &FakeHost) -> serde_json::Value {
        let files = host.files.lock().unwrap();
        let (_, body) = files
            .iter()
            .find(|(p, _)| p.ends_with(OPERATOR_MCP_FILE))
            .expect("an .mcp.json was written");
        serde_json::from_str(body).expect("valid JSON")
    }

    /// `operator.host=mefistos` on a hub with a public URL: the session is
    /// born on `mefistos`, its files go there, and the endpoint it is handed
    /// is the hub's public URL — loopback on another machine is nothing.
    #[tokio::test]
    async fn a_configured_host_gets_the_operator_and_the_hub_url() {
        let (store, _ssh, _reg) = fixture();
        {
            let s = store.lock().unwrap();
            s.upsert_host("mefistos").unwrap();
            s.set_setting(SETTING_OPERATOR_HOST, "mefistos").unwrap();
            s.set_setting(
                crate::service::hub::SETTING_PUBLIC_URL,
                "https://fleet.example.com",
            )
            .unwrap();
        }
        let host = FakeHost::new(&store);
        let row = ensure_operator_on(&store, &host).await.expect("born");
        assert_eq!(row.host_alias, "mefistos");
        assert_eq!(row.tmux_name, OPERATOR_TMUX_NAME);
        {
            let files = host.files.lock().unwrap();
            assert!(
                files.iter().all(|(p, _)| p.starts_with("mefistos:")),
                "every file goes to the configured host: {files:?}"
            );
        }
        let j = written_mcp_json(&host);
        assert_eq!(
            j["mcpServers"]["claude-fleet"]["url"],
            "https://fleet.example.com/mcp"
        );
        let s = store.lock().unwrap();
        assert_eq!(
            operator_ref(&s),
            Some(OperatorRef {
                host_alias: "mefistos".into(),
                tmux_name: OPERATOR_TMUX_NAME.into(),
            })
        );
    }

    /// The default home keeps its loopback endpoint even when a public URL
    /// is set: on the machine that serves the API, loopback is the one
    /// address that needs no proxy, no DNS and no allowlist.
    #[tokio::test]
    async fn the_local_operator_keeps_a_loopback_endpoint() {
        let (store, _ssh, _reg) = fixture();
        store
            .lock()
            .unwrap()
            .set_setting(
                crate::service::hub::SETTING_PUBLIC_URL,
                "https://fleet.example.com",
            )
            .unwrap();
        let host = FakeHost::new(&store);
        let row = ensure_operator_on(&store, &host).await.expect("born");
        assert_eq!(row.host_alias, OPERATOR_HOST);
        let j = written_mcp_json(&host);
        assert_eq!(
            j["mcpServers"]["claude-fleet"]["url"],
            "http://127.0.0.1:4180/mcp"
        );
    }

    /// A configured host the fleet does not have, on a fleet where no other
    /// host can take the agent either, refuses BEFORE anything is minted: no
    /// token, no project row, no reference, no session.
    #[tokio::test]
    async fn a_missing_configured_host_refuses_before_minting_anything() {
        let (store, _ssh, _reg) = fixture();
        {
            let s = store.lock().unwrap();
            s.set_setting(SETTING_OPERATOR_HOST, "ghost").unwrap();
            // `local` would otherwise be the fallback.
            s.set_host_hidden(OPERATOR_HOST, true).unwrap();
        }
        let host = FakeHost::new(&store);
        let err = ensure_operator_on(&store, &host)
            .await
            .expect_err("no such host");
        assert_eq!(err.code, codes::E_NOTFOUND, "{}", err.message);
        assert!(err.message.contains("ghost"), "{}", err.message);
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(host.files.lock().unwrap().is_empty());
        let s = store.lock().unwrap();
        assert!(tokens_named_ux_agent(&s).is_empty(), "nothing minted");
        assert_eq!(operator_ref(&s), None);
    }

    // ------------------------------------------------------------ failover

    /// A host row as a probe leaves it: `reachable`, and `claude` seen on
    /// it (`claude_version`) when it answered.
    fn probed(s: &Store, alias: &str, reachable: bool) {
        s.upsert_host(alias).unwrap();
        s.update_host_probe(alias, reachable, reachable.then_some("2.1.0"), None, 1)
            .unwrap();
    }

    #[test]
    fn the_home_is_the_configured_host_then_local_then_any_qualifying_host() {
        let s = Store::open_in_memory().unwrap();
        probed(&s, OPERATOR_HOST, true);
        probed(&s, "mefistos", true);
        probed(&s, "zeta", true);
        probed(&s, "alpha", true);
        let pick = |s: &Store, local: bool, avoid: Option<&str>| {
            pick_operator_home(&s.list_hosts().unwrap(), "mefistos", local, avoid)
        };

        assert_eq!(pick(&s, true, None).as_deref(), Some("mefistos"));
        probed(&s, "mefistos", false);
        assert_eq!(
            pick(&s, true, None).as_deref(),
            Some(OPERATOR_HOST),
            "the configured home is down: local, where the API is loopback"
        );
        assert_eq!(
            pick(&s, false, None).as_deref(),
            Some("alpha"),
            "no local host: the first qualifying host by alias"
        );
        s.set_host_provisioned("zeta", true).unwrap();
        assert_eq!(
            pick(&s, false, None).as_deref(),
            Some("zeta"),
            "a provisioned host before one that is not"
        );
        assert_eq!(pick(&s, false, Some("zeta")).as_deref(), Some("alpha"));

        // What a fallback is held to: reachable, visible, no org, claude.
        let org = s.add_org("acme", None, false).unwrap();
        s.set_host_org("zeta", Some(org.id)).unwrap();
        s.set_host_hidden("alpha", true).unwrap();
        probed(&s, "beta", false);
        s.upsert_host("gamma").unwrap(); // never probed: no claude seen
        assert_eq!(pick(&s, false, None), None, "nothing qualifies");

        // The configured home is not held to the claude rule (it was
        // chosen): back up, it is the home again. But not in an org: the
        // token is fleet-wide whoever chose the home (review w47-1).
        probed(&s, "mefistos", true);
        assert_eq!(pick(&s, false, None).as_deref(), Some("mefistos"));
        s.set_host_org("mefistos", Some(org.id)).unwrap();
        assert_eq!(pick(&s, false, None), None, "the home is in an org now");
        s.set_host_org(OPERATOR_HOST, Some(org.id)).unwrap();
        assert_eq!(
            pick(&s, true, None),
            None,
            "local in an org is no home either"
        );
    }

    /// Review w47-1: a host filed under an org strands the Control live on
    /// it. The next press starts it on an org-free host and revokes the old
    /// token, and never gives it back to the org's host.
    #[tokio::test]
    async fn a_control_on_a_host_filed_under_an_org_is_moved_off_it() {
        let store = store_with_an_operator_on("mefistos");
        let host = FakeHost::new(&store);
        {
            let s = store.lock().unwrap();
            let org = s.add_org("acme", None, false).unwrap();
            s.set_host_org("mefistos", Some(org.id)).unwrap();
        }
        let row = ensure_operator_on(&store, &host).await.expect("moved");
        assert_eq!(row.host_alias, OPERATOR_HOST);
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let s = store.lock().unwrap();
            assert_eq!(operator_ref(&s).unwrap().host_alias, OPERATOR_HOST);
            let live = tokens_named_ux_agent(&s)
                .into_iter()
                .filter(|t| t.revoked_at.is_none())
                .collect::<Vec<_>>();
            assert_eq!(live.len(), 1);
            assert_ne!(
                live[0].token_sha256, "the-old-sha",
                "the org host's token is revoked"
            );
        }

        // With no org-free host left, the refusal names the org.
        let store = store_with_an_operator_on("mefistos");
        let host = FakeHost::new(&store);
        {
            let s = store.lock().unwrap();
            let org = s.add_org("acme", None, false).unwrap();
            s.set_host_org("mefistos", Some(org.id)).unwrap();
            s.set_host_hidden(OPERATOR_HOST, true).unwrap();
        }
        let err = ensure_operator_on(&store, &host)
            .await
            .expect_err("nowhere");
        assert!(err.message.contains("org"), "{}", err.message);
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The operator recorded on `mefistos`, alive, with a live token —
    /// `ready` until `mefistos` stops answering.
    fn store_with_an_operator_on(alias: &str) -> Arc<Mutex<Store>> {
        let (store, _ssh, _reg) = fixture();
        {
            let s = store.lock().unwrap();
            s.set_setting(crate::mcp::SETTING_ENABLED, "true").unwrap();
            s.set_setting(SETTING_OPERATOR_HOST, alias).unwrap();
            probed(&s, alias, true);
            s.upsert_session(OPERATOR_TMUX_NAME, alias, None, None, 1, 1, "running", None)
                .unwrap();
            set_operator_ref(
                &s,
                &OperatorRef {
                    host_alias: alias.into(),
                    tmux_name: OPERATOR_TMUX_NAME.into(),
                },
            )
            .unwrap();
            s.insert_client_token(OPERATOR_CLIENT_NAME, "the-old-sha", "full")
                .unwrap();
            s.set_setting(SETTING_OPERATOR_TOKEN_SHA, "the-old-sha")
                .unwrap();
        }
        store
    }

    #[test]
    fn an_operator_on_a_host_that_went_down_is_host_down_naming_the_fallback() {
        let store = store_with_an_operator_on("mefistos");
        assert!(operator_status_with(&store, true).unwrap().ready);

        probed(&store.lock().unwrap(), "mefistos", false);
        let st = operator_status_with(&store, true).unwrap();
        assert!(!st.ready);
        assert_eq!(st.blocked.as_deref(), Some("host_down"));
        assert_eq!(st.host, "mefistos");
        assert_eq!(st.fallback.as_deref(), Some(OPERATOR_HOST));
        assert!(st.session.is_some(), "the stranded row comes back");

        // Lost too (the reboot that took the host down): still host_down,
        // since the `lost` button would restart it on the same dead host.
        store
            .lock()
            .unwrap()
            .mark_host_sessions_lost("mefistos", "test_lost", &[], 100, 0)
            .unwrap();
        let st = operator_status_with(&store, true).unwrap();
        assert_eq!(st.blocked.as_deref(), Some("host_down"));

        // Nowhere else to go: still host_down, with no fallback to offer.
        store
            .lock()
            .unwrap()
            .set_host_hidden(OPERATOR_HOST, true)
            .unwrap();
        let st = operator_status_with(&store, true).unwrap();
        assert_eq!(st.blocked.as_deref(), Some("host_down"));
        assert_eq!(st.fallback, None);
    }

    #[test]
    fn a_never_born_operator_whose_home_is_down_is_absent_while_a_fallback_exists() {
        let (store, _ssh, _reg) = fixture();
        {
            let s = store.lock().unwrap();
            s.set_setting(crate::mcp::SETTING_ENABLED, "true").unwrap();
            s.set_setting(SETTING_OPERATOR_HOST, "mefistos").unwrap();
            probed(&s, "mefistos", false);
        }
        let st = operator_status_with(&store, true).unwrap();
        assert_eq!(st.blocked.as_deref(), Some("absent"), "a press will work");
        assert_eq!(st.fallback.as_deref(), Some(OPERATOR_HOST));

        let st = operator_status_with(&store, false).unwrap();
        assert_eq!(
            st.blocked.as_deref(),
            Some("host_down"),
            "no local host and nothing else: the home is there but down"
        );
        assert_eq!(st.fallback, None);
    }

    /// The case this exists for: the operator lives on `mefistos`, which goes
    /// down. The next press starts it on a host that answers, records it
    /// there, and revokes the stranded session's token — one live token, the
    /// new one.
    #[tokio::test]
    async fn a_stranded_operator_is_born_again_on_a_reachable_host() {
        let store = store_with_an_operator_on("mefistos");
        let host = FakeHost::new(&store);
        let row = ensure_operator_on(&store, &host).await.expect("alive");
        assert_eq!(row.host_alias, "mefistos", "reachable: nothing to do");
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 0);

        probed(&store.lock().unwrap(), "mefistos", false);
        let row = ensure_operator_on(&store, &host).await.expect("moved");
        assert_eq!(row.host_alias, OPERATOR_HOST);
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let files = host.files.lock().unwrap();
            assert!(
                files.iter().all(|(p, _)| p.starts_with("local:")),
                "nothing is sent to the dead host: {files:?}"
            );
        }
        {
            let s = store.lock().unwrap();
            assert_eq!(
                operator_ref(&s),
                Some(OperatorRef {
                    host_alias: OPERATOR_HOST.into(),
                    tmux_name: OPERATOR_TMUX_NAME.into(),
                })
            );
            let live = tokens_named_ux_agent(&s)
                .into_iter()
                .filter(|t| t.revoked_at.is_none())
                .collect::<Vec<_>>();
            assert_eq!(live.len(), 1);
            assert_ne!(
                live[0].token_sha256, "the-old-sha",
                "the stranded token is revoked"
            );
        }
        assert!(operator_status_with(&store, true).unwrap().ready);

        // And it stays put when `mefistos` comes back: no churn.
        probed(&store.lock().unwrap(), "mefistos", true);
        let row = ensure_operator_on(&store, &host).await.unwrap();
        assert_eq!(row.host_alias, OPERATOR_HOST);
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Stranded with nowhere to go: refused before anything is minted, so the
    /// stranded session keeps its token for when its host comes back.
    #[tokio::test]
    async fn a_stranded_operator_with_nowhere_to_go_is_refused_and_keeps_its_token() {
        let store = store_with_an_operator_on("mefistos");
        {
            let s = store.lock().unwrap();
            probed(&s, "mefistos", false);
            s.set_host_hidden(OPERATOR_HOST, true).unwrap();
        }
        let host = FakeHost::new(&store);
        let err = ensure_operator_on(&store, &host)
            .await
            .expect_err("nowhere to go");
        assert_eq!(err.code, codes::E_HOST_OFFLINE, "{}", err.message);
        assert!(err.message.contains("mefistos"), "{}", err.message);
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        let s = store.lock().unwrap();
        assert_eq!(tokens_named_ux_agent(&s)[0].token_sha256, "the-old-sha");
        assert_eq!(operator_ref(&s).unwrap().host_alias, "mefistos");
    }

    /// Every LIVE client-token row the operator owns. A helper because both
    /// the count assertion and the "same token on both sides" assertion want
    /// it, and the name is the literal the brief pins.
    /// The birth answers Claude Code's workspace trust dialog for the
    /// directory it just filled — the operator on a fresh host sat at
    /// `stuck_kind: trust_prompt` otherwise — by merging into the host's
    /// `~/.claude.json` through the seam, under the absolute directory the
    /// session starts in, without touching what was already there.
    #[tokio::test]
    async fn the_birth_pre_trusts_the_operator_directory() {
        let (store, _ssh, _reg) = fixture();
        let host = FakeHost::new(&store);
        *host.claude_json.lock().unwrap() = r#"{
  "oauthAccount": { "emailAddress": "op@example.com" },
  "projects": { "/home/op/other": { "hasTrustDialogAccepted": false } }
}"#
        .to_string();
        let row = ensure_operator_on(&store, &host).await.unwrap();

        let v = written_claude_json(&host);
        let p = &v["projects"][host.dir.as_str()];
        assert_eq!(p["hasTrustDialogAccepted"], true);
        assert_eq!(
            p["enabledMcpjsonServers"],
            serde_json::json!(["claude-fleet"])
        );
        assert_eq!(
            v["oauthAccount"]["emailAddress"], "op@example.com",
            "read, merged, written"
        );
        assert_eq!(
            v["projects"]["/home/op/other"]["hasTrustDialogAccepted"],
            false
        );

        // Under the directory the session really starts in, or the entry
        // is for a path Claude Code never looks up.
        let s = lock(&store).unwrap();
        let base_path = s
            .project_base_path(row.project_id.unwrap())
            .unwrap()
            .expect("the operator's project row");
        assert_eq!(base_path, host.dir);
        assert!(v["projects"].get(&base_path).is_some());
    }

    /// [`FakeHost`] whose `pre_trust` fails the way a host with a corrupt
    /// `~/.claude.json` does.
    struct FailingTrustHost {
        inner: FakeHost,
    }

    #[async_trait::async_trait]
    impl OperatorHost for FailingTrustHost {
        async fn resolve_dir(&self, h: &str) -> Result<String, IpcError> {
            self.inner.resolve_dir(h).await
        }
        async fn write_files(
            &self,
            h: &str,
            d: &str,
            c: &[(&str, &str)],
            m: &str,
        ) -> Result<(), IpcError> {
            self.inner.write_files(h, d, c, m).await
        }
        async fn pre_trust(&self, _h: &str, _d: &str) -> Result<(), IpcError> {
            Err(IpcError::new(
                codes::E_PROVISION,
                "~/.claude.json is not valid JSON",
            ))
        }
        async fn start_session(
            &self,
            h: &str,
            project_id: i64,
            how: Start,
        ) -> Result<SessionRow, IpcError> {
            self.inner.start_session(h, project_id, how).await
        }
    }

    /// Pre-trust is part of delivering the files, not an afterthought: when
    /// it fails the birth stops there — no token is committed for a host the
    /// operator cannot run on, no session is started to sit at the dialog,
    /// and the next press retries from the top.
    #[tokio::test]
    async fn a_birth_that_cannot_pre_trust_starts_nothing_and_commits_no_token() {
        let (store, _ssh, _reg) = fixture();
        let host = FailingTrustHost {
            inner: FakeHost::new(&store),
        };
        let err = ensure_operator_on(&store, &host)
            .await
            .expect_err("the host's ~/.claude.json was refused");
        assert_eq!(err.code, codes::E_PROVISION);

        let s = lock(&store).unwrap();
        assert!(
            tokens_named_ux_agent(&s).is_empty(),
            "no token was committed"
        );
        assert!(s.get_setting(SETTING_OPERATOR_TOKEN_SHA).unwrap().is_none());
        assert!(operator_ref(&s).is_none(), "no reference was recorded");
        assert_eq!(
            host.inner.starts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no session was started"
        );
    }

    /// [`FakeHost`] whose session does not start: the files are written and
    /// the directory trusted, then `new_session` refuses.
    struct FailingStartHost {
        inner: FakeHost,
    }

    #[async_trait::async_trait]
    impl OperatorHost for FailingStartHost {
        async fn resolve_dir(&self, h: &str) -> Result<String, IpcError> {
            self.inner.resolve_dir(h).await
        }
        async fn write_files(
            &self,
            h: &str,
            d: &str,
            c: &[(&str, &str)],
            m: &str,
        ) -> Result<(), IpcError> {
            self.inner.write_files(h, d, c, m).await
        }
        async fn pre_trust(&self, h: &str, d: &str) -> Result<(), IpcError> {
            self.inner.pre_trust(h, d).await
        }
        async fn start_session(
            &self,
            _h: &str,
            _project_id: i64,
            _how: Start,
        ) -> Result<SessionRow, IpcError> {
            Err(IpcError::new(
                codes::E_EXISTS,
                "fleet-operator on htz already names a session; pick a different name",
            ))
        }
    }

    /// 2026-11-17: Control ran on one host and its account switch tried to
    /// move it to another, where the session did not start (`E_EXISTS`).
    /// Each try had already committed a new token, which revoked the one
    /// the running Control held: every call it made answered 401 while
    /// `operator_status` said `ready`. A move that does not start leaves
    /// the running Control the token it has.
    #[tokio::test]
    async fn a_move_that_does_not_start_leaves_the_running_control_its_token() {
        let store = store_with_an_operator_on("mefistos");
        probed(&store.lock().unwrap(), "htz", true);
        let host = FailingStartHost {
            inner: FakeHost::new(&store),
        };
        let plan = BirthPlan {
            prefer: Some("htz".into()),
            leave: Some("mefistos".into()),
            strict: false,
        };
        let err = ensure_operator_with(&store, &host, &plan)
            .await
            .expect_err("the session did not start");
        assert_eq!(err.code, codes::E_EXISTS, "{}", err.message);
        {
            let files = host.inner.files.lock().unwrap();
            assert!(
                files.iter().all(|(p, _)| p.starts_with("htz:")),
                "the move wrote to its target only: {files:?}"
            );
        }

        let s = store.lock().unwrap();
        let live = tokens_named_ux_agent(&s);
        assert_eq!(live.len(), 1, "one live token");
        assert_eq!(
            live[0].token_sha256, "the-old-sha",
            "the token the running Control holds is the live one"
        );
        assert_eq!(
            s.get_setting(SETTING_OPERATOR_TOKEN_SHA)
                .unwrap()
                .as_deref(),
            Some("the-old-sha")
        );
        assert_eq!(operator_ref(&s).unwrap().host_alias, "mefistos");
        drop(s);
        assert!(operator_status_with(&store, true).unwrap().ready);
    }

    /// Reviews w24-2, w21-6, w26-1: a strict move (a person's choice, the
    /// automatic switch) never falls back to another home under the login
    /// named for the chosen one, and never answers with a Control another
    /// birth placed meanwhile. Both refuse before anything changes.
    #[tokio::test]
    async fn a_strict_move_refuses_rather_than_falls_back() {
        let store = store_with_an_operator_on("mefistos");
        probed(&store.lock().unwrap(), "htz", false);
        let host = FakeHost::new(&store);
        let plan = BirthPlan {
            prefer: Some("htz".into()),
            leave: Some("mefistos".into()),
            strict: true,
        };
        let err = ensure_operator_with(&store, &host, &plan)
            .await
            .expect_err("htz cannot take it");
        assert_eq!(err.code, codes::E_INVALID_STATE, "{}", err.message);
        assert!(
            err.message.contains("Nothing was changed"),
            "{}",
            err.message
        );
        let count =
            |n: &std::sync::atomic::AtomicUsize| n.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(count(&host.starts), 0);
        {
            let s = store.lock().unwrap();
            assert_eq!(operator_ref(&s).unwrap().host_alias, "mefistos");
            assert_eq!(tokens_named_ux_agent(&s)[0].token_sha256, "the-old-sha");
        }

        // Control is live on mefistos, but the move was planned from zeta.
        probed(&store.lock().unwrap(), "htz", true);
        let plan = BirthPlan {
            prefer: Some("htz".into()),
            leave: Some("zeta".into()),
            strict: true,
        };
        let err = ensure_operator_with(&store, &host, &plan)
            .await
            .expect_err("moved meanwhile");
        assert_eq!(err.code, codes::E_CONFLICT, "{}", err.message);
        assert_eq!(count(&host.starts), 0);
    }

    /// A LOST recorded session holds no token: no process runs it, so a
    /// start elsewhere that fails gives it none back (w06-8). Reinstated,
    /// the old full-scope token sat live in a `.mcp.json` nobody read.
    #[tokio::test]
    async fn a_failed_start_gives_a_lost_session_no_token_back() {
        let store = store_with_an_operator_on("mefistos");
        {
            let s = store.lock().unwrap();
            probed(&s, "htz", true);
            s.mark_host_sessions_lost("mefistos", "test_lost", &[], 100, 0)
                .unwrap();
        }
        let host = FailingStartHost {
            inner: FakeHost::new(&store),
        };
        let plan = BirthPlan {
            prefer: Some("htz".into()),
            leave: None,
            strict: false,
        };
        ensure_operator_with(&store, &host, &plan)
            .await
            .expect_err("the session did not start");
        let s = store.lock().unwrap();
        let live = tokens_named_ux_agent(&s);
        assert!(
            live.iter().all(|t| t.token_sha256 != "the-old-sha"),
            "the lost session's token stays revoked: {live:?}"
        );
    }

    /// The other half of that day: the move's target still had a session
    /// under Control's name (left there when that host had stopped
    /// answering), and `new_session` refused the name on every try. The
    /// birth takes that session over instead.
    #[tokio::test]
    async fn a_birth_takes_over_the_session_control_left_on_that_host() {
        let store = store_with_an_operator_on("mefistos");
        {
            let s = store.lock().unwrap();
            probed(&s, "htz", true);
            s.upsert_session(OPERATOR_TMUX_NAME, "htz", None, None, 1, 1, "running", None)
                .unwrap();
        }
        let host = FakeHost::new(&store);
        let plan = BirthPlan {
            prefer: Some("htz".into()),
            leave: Some("mefistos".into()),
            strict: false,
        };
        let row = ensure_operator_with(&store, &host, &plan).await.unwrap();
        assert_eq!(row.host_alias, "htz");
        let count =
            |n: &std::sync::atomic::AtomicUsize| n.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!((count(&host.starts), count(&host.takeovers)), (1, 1));
        {
            let s = store.lock().unwrap();
            assert_eq!(operator_ref(&s).unwrap().host_alias, "htz");
            assert_ne!(tokens_named_ux_agent(&s)[0].token_sha256, "the-old-sha");
        }

        // A home with no such session is an ordinary start.
        let store = store_with_an_operator_on("mefistos");
        probed(&store.lock().unwrap(), "htz", true);
        let host = FakeHost::new(&store);
        ensure_operator_with(&store, &host, &plan).await.unwrap();
        assert_eq!((count(&host.starts), count(&host.takeovers)), (1, 0));
    }

    /// A start that fails on the host the recorded session is on has
    /// nothing to give back: the birth replaced that host's `.mcp.json`, so
    /// the token it committed is the one the host holds.
    #[tokio::test]
    async fn a_start_that_fails_on_the_same_host_keeps_the_token_it_wrote_there() {
        let store = store_with_an_operator_on("mefistos");
        store
            .lock()
            .unwrap()
            .mark_host_sessions_lost("mefistos", "test_lost", &[], 100, 0)
            .unwrap();
        let host = FailingStartHost {
            inner: FakeHost::new(&store),
        };
        ensure_operator_on(&store, &host)
            .await
            .expect_err("the session did not start");
        let s = store.lock().unwrap();
        let live = tokens_named_ux_agent(&s);
        assert_eq!(live.len(), 1);
        let written = written_mcp_json(&host.inner);
        let bearer = written["mcpServers"]["claude-fleet"]["headers"]["Authorization"]
            .as_str()
            .and_then(|h| h.strip_prefix("Bearer "))
            .expect("the header is a bearer token")
            .to_string();
        assert_eq!(
            live[0].token_sha256,
            crate::mcp::auth::sha256_hex(&bearer),
            "the live token is the one in the file on that host"
        );
    }

    /// Reviews w01-4, w12-2: `restart_session` reads no login as "keep the
    /// stored one", so a take-over told to use the host's own login over a
    /// stored profile has to name it.
    #[test]
    fn a_take_over_names_the_hosts_own_login_only_when_told_to() {
        let p = |x: &str| Some(x.to_string());
        assert_eq!(takeover_login(true, None, p("work")), p(""));
        assert_eq!(
            takeover_login(false, None, p("work")),
            None,
            "fleet's own pick at a birth keeps the stored login"
        );
        assert_eq!(takeover_login(true, p("work"), p("work")), None);
        assert_eq!(takeover_login(false, p("home"), p("work")), p("home"));
        assert_eq!(takeover_login(true, p("home"), None), p("home"));
        assert_eq!(takeover_login(true, None, None), None);
    }

    /// Reviews w15-2, w19-5: a birth lands on the host a person chose while
    /// it can take Control, and the status names it as the home. Once that
    /// host is filed under an org the pin no longer places Control there.
    #[tokio::test]
    async fn a_birth_lands_on_the_pinned_host_until_an_org_owns_it() {
        let pin = |store: &Arc<Mutex<Store>>| {
            let s = store.lock().unwrap();
            probed(&s, "htz", true);
            s.set_setting(
                crate::service::operator_login::SETTING_OPERATOR_LOGIN,
                r#"{"host_alias":"htz","profile":null}"#,
            )
            .unwrap();
        };
        let (store, _ssh, _reg) = fixture();
        pin(&store);
        assert_eq!(operator_status_with(&store, true).unwrap().host, "htz");
        let row = ensure_operator_on(&store, &FakeHost::new(&store))
            .await
            .expect("born");
        assert_eq!(row.host_alias, "htz");

        let (store, _ssh, _reg) = fixture();
        pin(&store);
        {
            let s = store.lock().unwrap();
            let org = s.add_org("Acme", None, false).unwrap().id;
            s.set_host_org("htz", Some(org)).unwrap();
        }
        assert_eq!(
            operator_status_with(&store, true).unwrap().host,
            OPERATOR_HOST
        );
        let host = FakeHost::new(&store);
        let row = ensure_operator_on(&store, &host).await.expect("born");
        assert_eq!(row.host_alias, OPERATOR_HOST);
        assert!(
            host.files
                .lock()
                .unwrap()
                .iter()
                .all(|(p, _)| p.starts_with("local:")),
            "no token is written to the org's host"
        );
    }

    /// The trust dialog is decided per login: the host's own config, and
    /// each profile's own `.claude.json` under `~/.claude-profiles`.
    #[test]
    fn the_directory_is_trusted_in_every_logins_config() {
        let files = trust_files(&[
            "tech_silvester".to_string(),
            "chuck".to_string(),
            "tech_silvester".to_string(),
            "../etc".to_string(),
            String::new(),
        ]);
        assert_eq!(
            files,
            vec![
                ("~/.claude".to_string(), "~/.claude.json".to_string()),
                (
                    "~/.claude-profiles/tech_silvester".to_string(),
                    "~/.claude-profiles/tech_silvester/.claude.json".to_string()
                ),
                (
                    "~/.claude-profiles/chuck".to_string(),
                    "~/.claude-profiles/chuck/.claude.json".to_string()
                ),
            ],
            "the host's own first, each profile once, no name that is not a profile"
        );
        assert_eq!(trust_files(&[]).len(), 1, "a host with no profiles");
        // Each pair is written through the guarded rewrite of its own login.
        let logins: Vec<_> = files.iter().map(|(d, _)| login_of(d)).collect();
        assert_eq!(logins, [None, Some("tech_silvester"), Some("chuck")]);
        for ((dir, file), login) in files.iter().zip(&logins) {
            assert_eq!(
                crate::service::provision::login_config(*login),
                (dir.clone(), file.clone())
            );
        }
    }

    fn tokens_named_ux_agent(s: &Store) -> Vec<crate::store::ClientTokenRow> {
        s.list_client_tokens(false)
            .unwrap()
            .into_iter()
            .filter(|t| t.name == "ux-agent")
            .collect()
    }

    /// The token the operator is handed must SEE the fleet it operates:
    /// its own session and the sessions of the person it acts for. Minted
    /// person-less, it resolved to a client whose `view_scope` refuses every
    /// row (`Caller::view_scope`: "client with no `person_id` → a REFUSING
    /// scope"), so the agent listed no sessions, `whoami` from its own pane
    /// was `E_NOTFOUND`, and `operator_status` answered `session: null`.
    #[tokio::test]
    async fn the_operator_token_sees_its_own_session_and_its_owners() {
        let (store, _ssh, _reg) = fixture();
        let owner = store
            .lock()
            .unwrap()
            .personal_owner_id()
            .unwrap()
            .expect("a fresh hub has a personal owner");
        let host = FakeHost::new(&store);
        let row = ensure_operator_on(&store, &host).await.expect("born");

        let token = {
            let j = written_mcp_json(&host);
            j["mcpServers"]["claude-fleet"]["headers"]["Authorization"]
                .as_str()
                .and_then(|h| h.strip_prefix("Bearer "))
                .expect("a bearer header")
                .to_string()
        };
        let s = store.lock().unwrap();
        // The real host starts the session with `hub_personal_owner` as its
        // owner (`LiveHost::start_session`); the fake writes a bare
        // row, so give it the owner the real one would.
        s.conn_ref()
            .execute(
                "UPDATE sessions SET owner_person_id = ?1, visibility = 'private' \
                 WHERE id = ?2",
                rusqlite::params![owner, row.id],
            )
            .unwrap();
        let other = s
            .upsert_session("cf-25", OPERATOR_HOST, None, None, 1, 1, "running", None)
            .unwrap();
        s.conn_ref()
            .execute(
                "UPDATE sessions SET owner_person_id = ?1, visibility = 'private' \
                 WHERE id = ?2",
                rusqlite::params![owner, other],
            )
            .unwrap();

        let caller = crate::mcp::auth::resolve_token(
            &token,
            "master-token",
            &[],
            &s.active_client_tokens().unwrap(),
            Some(owner),
        )
        .expect("the operator's token resolves");
        assert_eq!(caller.person(), Some(owner), "the token is the owner's");
        let scope = caller.view_scope(&s).unwrap();
        for (what, tmux) in [("its own", OPERATOR_TMUX_NAME), ("the owner's", "cf-25")] {
            let r = s.get_session(tmux, OPERATOR_HOST).unwrap().unwrap();
            assert_eq!(
                scope.sees_session_row(&r),
                crate::service::view_scope::Visibility::RowAndContent,
                "the operator must see {what} session"
            );
        }
    }

    /// `ensure_operator` runs on every press of the button. Twice over it
    /// must leave one project, one session and one token — not three.
    #[tokio::test]
    async fn ensure_operator_is_idempotent() {
        let (store, _ssh, _reg) = fixture();
        let host = FakeHost::new(&store);
        let first = ensure_operator_on(&store, &host).await.expect("first");
        let second = ensure_operator_on(&store, &host).await.expect("second");
        assert_eq!(first.id, second.id, "the same session comes back");
        assert_eq!(
            host.starts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second call must not start a second session"
        );

        // The file on the host and the hash in the database must be the
        // SAME token. Nothing else checks this: `insert_client_token` stores
        // only a hash, so a bug that wrote the wrong secret into `.mcp.json`
        // would leave both sides individually well-formed and the agent
        // permanently unauthorised.
        let files = host.files.lock().unwrap();
        // The brainstorming skill is born with the operator (slice C0), in
        // its own directory, so it never waits on a catalog sync.
        let skill = files
            .iter()
            .find(|(p, _)| p == &format!("{OPERATOR_HOST}:{}/{BRAINSTORM_SKILL_PATH}", host.dir))
            .expect("the brainstorming skill is written into the operator's directory");
        assert_eq!(skill.1, BRAINSTORM_SKILL);
        let (path, body) = files
            .iter()
            .find(|(p, _)| p.ends_with(OPERATOR_MCP_FILE))
            .expect("the operator's MCP config is written");
        assert_eq!(
            path,
            &format!("{OPERATOR_HOST}:{}/{OPERATOR_MCP_FILE}", host.dir)
        );
        let v: serde_json::Value = serde_json::from_str(body).expect("valid JSON");
        let auth = v["mcpServers"]["claude-fleet"]["headers"]["Authorization"]
            .as_str()
            .expect("a bearer header");
        let written = auth
            .strip_prefix("Bearer ")
            .expect("the header is a bearer token");
        assert_eq!(
            crate::mcp::auth::sha256_hex(written),
            store
                .lock()
                .unwrap()
                .get_setting(SETTING_OPERATOR_TOKEN_SHA)
                .unwrap()
                .expect("the operator token hash is recorded"),
            "the token handed to the host must be the one the database vouches for"
        );
        // It is also the token the client-token row carries, so revoking
        // `ux-agent` really does disarm the file on the host.
        assert_eq!(
            crate::mcp::auth::sha256_hex(written),
            tokens_named_ux_agent(&store.lock().unwrap())[0].token_sha256,
        );
        drop(files);

        let s = store.lock().unwrap();
        let projects: Vec<_> = s
            .list_projects()
            .unwrap()
            .into_iter()
            .filter(|p| p.system)
            .collect();
        assert_eq!(projects.len(), 1, "one operator project, not two");
        assert_eq!(
            tokens_named_ux_agent(&s).len(),
            1,
            "one operator token, not two"
        );
        assert_eq!(
            operator_ref(&s),
            Some(OperatorRef {
                host_alias: "local".into(),
                tmux_name: OPERATOR_TMUX_NAME.into(),
            })
        );
    }

    /// The ordering guard for `configured_port`. A fleet whose control API
    /// has never been enabled must be refused BEFORE anything is written:
    /// with the port lookup below the token work, every press revoked the
    /// live token, inserted a replacement that could never be delivered and
    /// recorded its hash, and only then returned the refusal.
    #[tokio::test]
    async fn a_fleet_with_no_control_api_is_refused_before_anything_is_mutated() {
        let (store, _ssh, _reg) = fixture();
        // A token the operator already holds, to prove it survives.
        {
            let s = lock(&store).unwrap();
            s.set_setting(crate::mcp::SETTING_TOKEN, "").unwrap();
            s.insert_client_token(OPERATOR_CLIENT_NAME, "the-old-sha", "full")
                .unwrap();
        }
        let host = FakeHost::new(&store);

        let err = ensure_operator_on(&store, &host)
            .await
            .expect_err("no control API, no operator");
        assert_eq!(err.code, codes::E_PROVISION);

        let s = lock(&store).unwrap();
        assert_eq!(
            tokens_named_ux_agent(&s)[0].token_sha256,
            "the-old-sha",
            "the live token must not be revoked by a press that cannot succeed"
        );
        assert_eq!(tokens_named_ux_agent(&s).len(), 1);
        assert!(
            s.get_setting(SETTING_OPERATOR_TOKEN_SHA).unwrap().is_none(),
            "no hash is recorded for a token that was never minted"
        );
        assert!(
            s.list_projects().unwrap().iter().all(|p| !p.system),
            "no operator project row either"
        );
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(host.files.lock().unwrap().is_empty());
    }

    // ------------------------------------------------------- operator_status

    #[test]
    fn a_hub_without_a_local_host_says_so_instead_of_absent() {
        // The operator runs on `local` (`OPERATOR_HOST`). A hub started with
        // `hub.local_host=false` has none, so `ensure_operator` can never
        // succeed there — reporting "absent" put a "Wake the agent" button in
        // front of a press that silently did nothing.
        let (store, _ssh, _reg) = fixture();
        {
            let s = store.lock().unwrap();
            s.set_setting(crate::mcp::SETTING_ENABLED, "true").unwrap();
        }
        // `disable_local_host()` is process-global and one-way, so the pure
        // form is what a test can reach — the same split `check_local_allowed`
        // already uses.
        let st = operator_status_with(&store, false).unwrap();
        assert!(!st.ready);
        assert_eq!(st.blocked.as_deref(), Some("no_host"));
        assert_eq!(st.host, "local");
        assert!(st.session.is_none());

        // With a local host it is the ordinary never-born answer.
        let st = operator_status_with(&store, true).unwrap();
        assert_eq!(st.blocked.as_deref(), Some("absent"));
    }

    #[test]
    fn the_operator_host_setting_defaults_to_local_and_ignores_blank() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(read_operator_host(&s), "local");
        s.set_setting(SETTING_OPERATOR_HOST, " mefistos ").unwrap();
        assert_eq!(read_operator_host(&s), "mefistos", "trimmed");
        s.set_setting(SETTING_OPERATOR_HOST, "   ").unwrap();
        assert_eq!(read_operator_host(&s), "local", "blank reads as unset");
    }

    #[test]
    fn a_configured_host_that_is_not_in_the_fleet_is_no_host_and_is_named() {
        // `operator.host=mefistos` on a hub without a local host: the answer
        // depends on whether `mefistos` exists, not on `local` any more.
        let (store, _ssh, _reg) = fixture();
        {
            let s = store.lock().unwrap();
            s.set_setting(crate::mcp::SETTING_ENABLED, "true").unwrap();
            s.set_setting(SETTING_OPERATOR_HOST, "mefistos").unwrap();
        }
        let st = operator_status_with(&store, false).unwrap();
        assert_eq!(st.blocked.as_deref(), Some("no_host"));
        assert_eq!(st.host, "mefistos", "the panel names the missing host");

        store.lock().unwrap().upsert_host("mefistos").unwrap();
        let st = operator_status_with(&store, false).unwrap();
        assert_eq!(
            st.blocked.as_deref(),
            Some("absent"),
            "with the host present, a hub without `local` is no obstacle"
        );
        assert_eq!(st.host, "mefistos");
    }

    #[test]
    fn status_names_why_the_agent_cannot_work() {
        let (store, _ssh, _reg) = fixture();

        // The control API has to be turned ON for "absent" to be the
        // never-born answer: `operator_status` checks `enabled` FIRST (see
        // its doc comment), so an API that has never been enabled reports
        // "no_mcp" regardless of whether a reference exists. `fixture()`
        // only sets a master token, not `mcp.enabled` — this is that
        // missing setup, not a workaround for the function.
        {
            let s = store.lock().unwrap();
            s.set_setting(crate::mcp::SETTING_ENABLED, "true").unwrap();
        }

        // Never born.
        let st = operator_status(&store).unwrap();
        assert!(!st.ready);
        assert_eq!(st.blocked.as_deref(), Some("absent"));
        assert!(st.session.is_none());

        // Born, but the control API is off: an agent with no tools is a
        // chatbot, and the panel must say so rather than let it apologise.
        // This wins even though a reference is already on record, because
        // the enabled check runs before the reference is even looked up.
        {
            let s = store.lock().unwrap();
            s.set_setting(crate::mcp::SETTING_ENABLED, "false").unwrap();
            set_operator_ref(
                &s,
                &OperatorRef {
                    host_alias: "local".into(),
                    tmux_name: OPERATOR_TMUX_NAME.into(),
                },
            )
            .unwrap();
        }
        assert_eq!(
            operator_status(&store).unwrap().blocked.as_deref(),
            Some("no_mcp")
        );

        // Re-enable and give the reference a real session row, lost the way
        // a host reboot or a killed pane leaves it — `lost_at` set, status
        // `ghost`.
        let session_id = {
            let s = store.lock().unwrap();
            s.set_setting(crate::mcp::SETTING_ENABLED, "true").unwrap();
            let id = s
                .upsert_session(
                    OPERATOR_TMUX_NAME,
                    OPERATOR_HOST,
                    None,
                    None,
                    1,
                    1,
                    "running",
                    None,
                )
                .unwrap();
            // `probe_started_at: 0` disables the staleness guard so a
            // freshly-inserted row (no `last_reconciled_at` yet) is still
            // eligible — see `store::reconcile::ghost_cutoff`.
            s.mark_host_sessions_lost(OPERATOR_HOST, "test_lost", &[], 100, 0)
                .unwrap();
            id
        };
        let st = operator_status(&store).unwrap();
        assert!(!st.ready);
        assert_eq!(st.blocked.as_deref(), Some("lost"));
        assert!(
            st.session.as_ref().is_some_and(|s| s.lost_at.is_some()),
            "the lost session's own row comes back, so the panel can show when"
        );

        // Revive it (the recreate flow's own `restore_session`, which is
        // what a real recreate does) and mint a token, but revoke it
        // straight away — a deliberate act that must not re-mint itself.
        {
            let s = store.lock().unwrap();
            s.restore_session(session_id).unwrap();
            let sha = "deadbeef-token-sha";
            s.insert_client_token(OPERATOR_CLIENT_NAME, sha, "full")
                .unwrap();
            s.set_setting(SETTING_OPERATOR_TOKEN_SHA, sha).unwrap();
            s.revoke_client_token(OPERATOR_CLIENT_NAME).unwrap();
        }
        let st = operator_status(&store).unwrap();
        assert!(!st.ready);
        assert_eq!(st.blocked.as_deref(), Some("token_revoked"));
        assert!(st.session.is_some(), "the session itself is fine");

        // Mint a live one under the same name and it is finally ready.
        {
            let s = store.lock().unwrap();
            let sha = "a-live-token-sha";
            s.insert_client_token(OPERATOR_CLIENT_NAME, sha, "full")
                .unwrap();
            s.set_setting(SETTING_OPERATOR_TOKEN_SHA, sha).unwrap();
        }
        let st = operator_status(&store).unwrap();
        assert!(st.ready);
        assert!(st.blocked.is_none());
        assert!(st.session.is_some());

        // Past the device max age the auth layer refuses that token as it
        // refuses a revoked one, so the status says so too and the panel
        // offers Replace, rather than reading `ready` while every call 401s.
        {
            let s = store.lock().unwrap();
            s.set_setting(crate::service::settings::DEVICE_TOKEN_MAX_AGE_DAYS, "1")
                .unwrap();
            s.conn_for_test()
                .execute(
                    "UPDATE client_tokens SET created_at = created_at - 2 * 86400 \
                     WHERE token_sha256 = 'a-live-token-sha'",
                    [],
                )
                .unwrap();
        }
        let st = operator_status(&store).unwrap();
        assert!(!st.ready, "an expired token is not ready");
        assert_eq!(st.blocked.as_deref(), Some("token_revoked"));
        assert!(st.session.is_some(), "the session itself is fine");
    }

    /// A failing `write_files` must not leave the operator's token
    /// committed. This is `provision::resolve_host_token` /
    /// `commit_host_token`'s rule — "a failed provision never strands a host
    /// on a token it never received" — applied to the one other place in the
    /// codebase that hands a host a secret: mint, deliver, THEN commit.
    #[tokio::test]
    async fn a_token_the_host_never_received_is_never_committed() {
        let (store, _ssh, _reg) = fixture();
        // A token the operator already holds and is working with.
        {
            let s = lock(&store).unwrap();
            s.insert_client_token(OPERATOR_CLIENT_NAME, "the-live-sha", "full")
                .unwrap();
            s.set_setting(SETTING_OPERATOR_TOKEN_SHA, "the-live-sha")
                .unwrap();
        }
        let host = FailingWriteHost {
            inner: FakeHost::new(&store),
        };
        let err = ensure_operator_on(&store, &host)
            .await
            .expect_err("the host refused the files");
        assert_eq!(err.code, codes::E_PROVISION);

        let s = lock(&store).unwrap();
        assert_eq!(
            tokens_named_ux_agent(&s).len(),
            1,
            "the replacement was never inserted"
        );
        assert_eq!(
            tokens_named_ux_agent(&s)[0].token_sha256,
            "the-live-sha",
            "the token that IS on a host must survive a birth that never delivered its replacement"
        );
        assert_eq!(
            s.get_setting(SETTING_OPERATOR_TOKEN_SHA)
                .unwrap()
                .as_deref(),
            Some("the-live-sha"),
            "and the database still vouches for it"
        );
        assert_eq!(
            host.inner.starts.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    /// Two presses of the button at the same instant.
    ///
    /// Before the birth lock, both passed guard #1 (no reference recorded
    /// yet), both minted a token and each revoked the other's — and because
    /// the store block and the `.mcp.json` write are separately ordered, the
    /// host could end up holding a token the database had already revoked.
    /// Every MCP call would then 401 while `operator_status` still answered
    /// `ready`, and guard #1 would short-circuit every later press, so
    /// nothing re-minted. The assertions below are the three halves of that:
    /// one session, one token, and the token on the host is the one the
    /// database vouches for.
    #[tokio::test]
    async fn two_presses_at_once_mint_one_operator() {
        let (store, _ssh, _reg) = fixture();
        // A host that yields at every await point. `FakeHost`'s own futures
        // are ready on the first poll, so `join!` would run one press to
        // completion before starting the other and the race could not
        // happen at all — the interleaving this test is about only exists
        // because the real host side talks to a disk and a tmux server.
        let host = YieldingHost {
            inner: FakeHost::new(&store),
        };
        let (a, b) = tokio::join!(
            ensure_operator_on(&store, &host),
            ensure_operator_on(&store, &host)
        );
        let a = a.expect("first press");
        let b = b.expect("second press");
        assert_eq!(a.id, b.id, "both presses name the same session");
        assert_eq!(
            host.inner.starts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a second overlapping press must not start a second session"
        );

        let files = host.inner.files.lock().unwrap();
        let written: Vec<&String> = files
            .iter()
            .filter(|(p, _)| p.ends_with(OPERATOR_MCP_FILE))
            .map(|(_, body)| body)
            .collect();
        assert_eq!(written.len(), 1, "one `.mcp.json` write, not two");
        let v: serde_json::Value = serde_json::from_str(written[0]).unwrap();
        let token = v["mcpServers"]["claude-fleet"]["headers"]["Authorization"]
            .as_str()
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap()
            .to_string();
        drop(files);

        let s = lock(&store).unwrap();
        let live = tokens_named_ux_agent(&s);
        assert_eq!(live.len(), 1, "one operator token, not two");
        assert_eq!(
            crate::mcp::auth::sha256_hex(&token),
            live[0].token_sha256,
            "the token on the host must be the live one, or every call 401s forever"
        );
        assert_eq!(
            s.get_setting(SETTING_OPERATOR_TOKEN_SHA)
                .unwrap()
                .as_deref(),
            Some(crate::mcp::auth::sha256_hex(&token).as_str()),
        );
    }

    /// [`FakeHost`] that yields to the runtime at every await point, so two
    /// concurrent `ensure_operator_on` calls really do interleave.
    struct YieldingHost {
        inner: FakeHost,
    }

    #[async_trait::async_trait]
    impl OperatorHost for YieldingHost {
        async fn resolve_dir(&self, h: &str) -> Result<String, IpcError> {
            tokio::task::yield_now().await;
            self.inner.resolve_dir(h).await
        }
        async fn write_files(
            &self,
            h: &str,
            d: &str,
            c: &[(&str, &str)],
            m: &str,
        ) -> Result<(), IpcError> {
            tokio::task::yield_now().await;
            self.inner.write_files(h, d, c, m).await
        }
        async fn pre_trust(&self, h: &str, d: &str) -> Result<(), IpcError> {
            tokio::task::yield_now().await;
            self.inner.pre_trust(h, d).await
        }
        async fn start_session(
            &self,
            h: &str,
            project_id: i64,
            how: Start,
        ) -> Result<SessionRow, IpcError> {
            tokio::task::yield_now().await;
            self.inner.start_session(h, project_id, how).await
        }
    }

    /// [`FakeHost`] whose `write_files` fails the way a host with no disk
    /// space or no SSH does.
    struct FailingWriteHost {
        inner: FakeHost,
    }

    #[async_trait::async_trait]
    impl OperatorHost for FailingWriteHost {
        async fn resolve_dir(&self, h: &str) -> Result<String, IpcError> {
            self.inner.resolve_dir(h).await
        }
        async fn write_files(
            &self,
            _h: &str,
            _d: &str,
            _c: &[(&str, &str)],
            _m: &str,
        ) -> Result<(), IpcError> {
            Err(IpcError::new(codes::E_PROVISION, "no space left on device"))
        }
        async fn pre_trust(&self, h: &str, d: &str) -> Result<(), IpcError> {
            self.inner.pre_trust(h, d).await
        }
        async fn start_session(
            &self,
            h: &str,
            project_id: i64,
            how: Start,
        ) -> Result<SessionRow, IpcError> {
            self.inner.start_session(h, project_id, how).await
        }
    }

    // --------------------------------------------- the guard's call sites

    /// One place that must call [`refuse_if_operator`], or the operator can
    /// be ended by the conversation asking for it.
    struct GuardSite {
        /// Named in the failure message.
        what: &'static str,
        source: &'static str,
        signature: &'static str,
        /// The literal the guard is called with, which is also what the
        /// refusal message names.
        label: &'static str,
    }

    /// The source of the top-level item starting with `signature`, ending at
    /// its closing brace. Only a top-level item's closing brace sits at
    /// column 0 once rustfmt has run, so the slice cannot run on into the
    /// next item. (The twin of `lifecycle_tests::item_source`; duplicated
    /// rather than shared because these are two private test modules in
    /// different files and the function is eight lines.)
    fn item_source<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source.find(signature).unwrap_or_else(|| {
            panic!("`{signature}` is no longer in its file — update this test to follow it")
        });
        let rest = &source[start..];
        let end = rest
            .find("\n}\n")
            .unwrap_or_else(|| panic!("`{signature}` has no closing brace at column 0"));
        &rest[..end + 3]
    }

    /// Every session-addressed operation the design named, pinned in the
    /// source of the function that performs it.
    ///
    /// Behavioural tests exist below for the two entry points that can be
    /// driven without a tmux server; the rest reach a host before they can
    /// be observed (and macOS CI has no tmux at all), so their call is
    /// pinned here instead, in the style of `lifecycle_tests`'
    /// `every_path_that_creates_a_tmux_session_forgets_the_kill_first`.
    ///
    /// This test exists because deleting the guard from any of these sites
    /// once left the whole workspace green — which is exactly how
    /// `restart_session` was found to have no guard at all.
    #[test]
    fn every_session_addressed_operation_asks_the_guard_first() {
        const LIFECYCLE: &str = include_str!("sessions/lifecycle.rs");
        const SAFE_KILL: &str = include_str!("safe_kill.rs");
        const MOVE: &str = include_str!("move_session/mod.rs");
        let sites = [
            GuardSite {
                what: "kill_session_with",
                source: LIFECYCLE,
                signature: "pub(super) async fn kill_session_with(",
                label: "kill_session",
            },
            GuardSite {
                // The body moved into `rename_session_with` (the tmux
                // executor as a parameter, so a test can drive the rename
                // race with a fake); `rename_session` only builds the
                // executor and calls it, the same shape as `kill_session`.
                what: "rename_session_with",
                source: LIFECYCLE,
                signature: "pub(super) async fn rename_session_with(",
                label: "rename_session",
            },
            GuardSite {
                what: "recreate_session",
                source: LIFECYCLE,
                signature: "pub async fn recreate_session(",
                label: "recreate_session",
            },
            GuardSite {
                what: "safe_kill_session",
                source: SAFE_KILL,
                signature: "pub async fn safe_kill_session(",
                label: "safe_kill_session",
            },
            GuardSite {
                // The guard moved into `gather()` when the move's opening
                // sequence was extracted so a dry run (`preview()`, Task 3 of
                // the transfer-preflight project) could run exactly the
                // move's own checks — `gather()` is now the one place that
                // calls the guard, and `move_session_inner` calls `gather()`
                // (pinned by the assertion just below this loop). The guard
                // still runs before any step, on every real move; only the
                // function that holds the call moved.
                what: "gather",
                source: MOVE,
                signature: "async fn gather(",
                label: "move_session",
            },
        ];
        for site in &sites {
            let body = item_source(site.source, site.signature);
            assert!(
                body.contains("refuse_if_operator("),
                "{} no longer calls refuse_if_operator — the agent can be ended by the \
                 conversation that asked for it",
                site.what
            );
            assert!(
                body.contains(&format!("\"{}\"", site.label)),
                "{}'s guard must name `{}`, so the refusal says what was attempted",
                site.what,
                site.label
            );
        }
        // The guard living inside `gather()` only protects a real move if
        // `move_session_inner` actually calls `gather()` — pin the chain end
        // to end, so the guard cannot be lost by `move_session_inner` quietly
        // ceasing to call it (e.g. inlining its own copy of the opening
        // sequence again).
        let move_session_inner_body = item_source(MOVE, "async fn move_session_inner(");
        assert!(
            move_session_inner_body.contains("gather("),
            "move_session_inner no longer calls gather() — the move would run \
             without the operator guard, since that is the only place gather() \
             (and the guard inside it) is reached from"
        );
    }

    /// `restart_session` is the one session-addressed operation the design
    /// named that is deliberately NOT guarded. This test is the written
    /// record the omission never had: it fails if someone "fixes" it, and
    /// the message says why they should not.
    #[test]
    fn restart_session_is_deliberately_exempt_from_the_guard() {
        const LIFECYCLE: &str = include_str!("sessions/lifecycle.rs");
        let body = item_source(LIFECYCLE, "pub async fn restart_session(");
        assert!(
            !body.contains("refuse_if_operator("),
            "restart_session must stay unguarded: it IS the panel's `lost` recovery \
             (`restartOperator()` in src/lib/operator.ts), so a guard here would make the \
             agent refuse the one button that brings it back. Restarting is also not \
             destructive — the row, the transcript and the conversation all survive. If \
             you want it guarded, give the operator path a bypass FIRST."
        );
        assert!(
            body.contains("EXEMPT"),
            "the exemption must be argued at the site, not only here"
        );
    }

    /// The operator is never the fleet controller. It registered itself once
    /// (the control skill says to), and the panel's `lost` restart answered
    /// `E_SELF_TARGET` from then on. Any other session still registers.
    #[test]
    fn the_operator_is_refused_as_the_fleet_controller() {
        let s = Store::open_in_memory().unwrap();
        set_operator_ref(
            &s,
            &OperatorRef {
                host_alias: "mefistos".into(),
                tmux_name: OPERATOR_TMUX_NAME.into(),
            },
        )
        .unwrap();
        let err = refuse_operator_as_controller(&s, "mefistos", OPERATOR_TMUX_NAME).unwrap_err();
        assert_eq!(err.code, codes::E_FORBIDDEN, "{}", err.message);
        refuse_operator_as_controller(&s, "mac", OPERATOR_TMUX_NAME)
            .expect("the same name on another host is not the operator");
        refuse_operator_as_controller(&s, "mefistos", "dev-fleet").unwrap();
    }

    #[test]
    fn the_operating_instructions_say_not_to_register_as_controller() {
        assert!(claude_md().contains("skip `register_self`"));
    }

    // ------------------------------------------- the guard, driven for real

    /// The operator, recorded and alive, with the control API on.
    fn store_with_a_live_operator() -> Arc<Mutex<Store>> {
        let (store, _ssh, _reg) = fixture();
        {
            let s = lock(&store).unwrap();
            s.set_setting(crate::mcp::SETTING_ENABLED, "true").unwrap();
            s.upsert_session(
                OPERATOR_TMUX_NAME,
                OPERATOR_HOST,
                None,
                None,
                1,
                1,
                "running",
                None,
            )
            .unwrap();
            set_operator_ref(
                &s,
                &OperatorRef {
                    host_alias: OPERATOR_HOST.into(),
                    tmux_name: OPERATOR_TMUX_NAME.into(),
                },
            )
            .unwrap();
        }
        store
    }

    /// `kill_session` and `safe_kill_session` aimed at the operator, through
    /// their real entry points. Neither reaches a host: the guard is the
    /// first thing after argument validation, and without it both would fall
    /// through to a store lookup (`E_NOTFOUND` / the row) rather than an
    /// `E_FORBIDDEN` — so a dropped guard fails this test loudly.
    #[tokio::test]
    async fn the_kill_paths_refuse_the_operator_through_their_real_entry_points() {
        let store = store_with_a_live_operator();
        let ssh = Arc::new(crate::ssh::SshClient::new());

        let err = crate::service::sessions::kill_session(
            crate::service::sessions::KillSessionArgs {
                host_alias: OPERATOR_HOST.to_string(),
                name: OPERATOR_TMUX_NAME.to_string(),
                force: false,
            },
            &store,
            &ssh,
        )
        .await
        .expect_err("kill_session must refuse the operator");
        assert_eq!(err.code, codes::E_FORBIDDEN, "{}", err.message);

        let err = crate::service::safe_kill::safe_kill_session(
            crate::service::safe_kill::SafeKillSessionArgs {
                host_alias: OPERATOR_HOST.to_string(),
                tmux_name: OPERATOR_TMUX_NAME.to_string(),
            },
            &store,
            &ssh,
        )
        .await
        .expect_err("safe_kill_session must refuse the operator");
        assert_eq!(err.code, codes::E_FORBIDDEN, "{}", err.message);
    }
}
