//! Sending prompts to sessions (single and broadcast), recording the prompt
//! outcome and timeline events, and capturing pane output.

use super::*;
use crate::ipc_error::codes;
use crate::ipc_error::lock;

/// Largest prompt body (bytes, after normalisation) a single send carries.
/// The body rides the command line base64-encoded (ssh has no stdin path on
/// an agent-routed host): 64 KiB × 4/3 stays under Linux's 128 KiB per-argv
/// string, with room for the script around it.
pub const MAX_PROMPT_BYTES: usize = 65_536;

/// Make a prompt body safe to type: `\r\n` and a lone `\r` become `\n` (a
/// CRLF client's prompt otherwise reaches the REPL as several submissions,
/// since `\r` is Return there); any other control character except `\n` and
/// `\t` is refused — an ESC or Ctrl-C byte in a body would interrupt or kill
/// the recipient. Caps the size at [`MAX_PROMPT_BYTES`].
pub fn normalize_prompt_body(prompt: &str) -> Result<String, IpcError> {
    let folded = prompt.replace("\r\n", "\n").replace('\r', "\n");
    if let Some(c) = folded
        .chars()
        .find(|c| c.is_control() && *c != '\n' && *c != '\t')
    {
        return Err(IpcError::new(
            codes::E_VALIDATE,
            format!(
                "prompt contains a control character (U+{:04X}); only newline and tab are allowed",
                c as u32
            ),
        ));
    }
    if folded.len() > MAX_PROMPT_BYTES {
        return Err(IpcError::new(
            codes::E_VALIDATE,
            format!(
                "prompt is {} bytes; the limit is {MAX_PROMPT_BYTES} bytes",
                folded.len()
            ),
        ));
    }
    Ok(folded)
}

/// The one shell script that delivers a prompt to a session, in a single
/// round trip:
///
/// 0. `set -o pipefail`, so the body can never be pasted in PART: without
///    it a pipeline reports only its last command's status, and a `base64`
///    that dies half-way (a truncated argv, an OOM) still leaves
///    `load-buffer` succeeding on the bytes it did receive — a truncated
///    prompt, pasted and submitted, indistinguishable from what was asked
///    for;
/// 1. pick the target: the row's known pane id when it still belongs to
///    this session (a split window's active pane is the shell, not Claude),
///    else the EXACT session target `=<name>:` (a bare name would let tmux
///    prefix-match another session);
/// 2. `printf … | base64 -d | tmux load-buffer -b <buffer> -` — the body
///    never touches shell quoting, tmux key-name parsing or the 150 ms
///    typing race;
/// 3. `tmux paste-buffer -p -d` — bracketed paste when the pane asked for
///    it (Claude Code does), so the REPL sees one paste with an unambiguous
///    end marker and internal newlines stay soft; on failure (e.g. a stale
///    target) the buffer is explicitly deleted so it can't leak on the
///    host, and the chain stops there — Enter never fires after a failed
///    paste. The cleanup's own stderr is discarded: a "no buffer fleet-…"
///    from deleting a buffer that was never loaded would otherwise BE the
///    `E_TMUX` message, in place of the failure that caused it;
/// 4. when `submit`, a short settle and ONE Enter.
///
/// A single trailing newline is stripped so it cannot pre-submit the body.
/// An empty body presses Enter only when `submit` is true (the Conversation
/// tab's "Press Enter" chip); with `submit = false` an empty body is a
/// no-op — nothing is typed and nothing is pressed.
pub fn build_send_script(
    tmux_name: &str,
    pane_id: Option<&str>,
    body: &str,
    buffer: &str,
    submit: bool,
) -> String {
    build_send_script_guarded(tmux_name, pane_id, body, buffer, submit, false)
}

/// The exit status of a typing script that typed nothing because the pane
/// holds a bare login shell: the agent has exited (review w09-1).
pub(super) const AGENT_EXITED_STATUS: i32 = 97;

/// The detail key on the `E_INVALID_STATE` a typing script's exit
/// [`AGENT_EXITED_STATUS`] becomes: proof that the agent is gone and that
/// nothing was typed ([`agent_exited`]).
pub(super) const AGENT_EXITED_DETAIL: &str = "agent_exited";

/// Whether `e` is the typing guard's "the agent has exited" refusal.
pub(super) fn agent_exited(e: &IpcError) -> bool {
    e.details
        .as_ref()
        .and_then(|d| d.get(AGENT_EXITED_DETAIL))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// The exit status of a typing script that found its own paste already in
/// the pane: an earlier run of the same script was cut off after the paste.
pub(super) const ALREADY_PASTED_STATUS: i32 = 98;

/// The step of a typing script that refuses a pane whose agent has exited.
/// An agent's pane command ends in `; exec ${SHELL:-/bin/zsh} -l`, so after
/// `/exit`, a crash or a failed self-update the tmux session lives on as a
/// login shell, and a prompt pasted there would be run as shell commands.
///
/// "A bare shell" is decided on two facts about the pane's first process,
/// not on a name (review r5-03-1; `pane_current_command` cannot tell, it
/// names the launcher shell while the agent runs under it):
///
/// * it holds the terminal itself (`tpgid` is its own pid), so no job runs
///   on top of it: an agent a person started by hand from that shell, as a
///   binary or through a wrapper script, is the foreground job and passes;
/// * its command line is a shell and nothing but flags, none of them `-c`:
///   the fleet launcher (`sh -c '…; exec $SHELL -l'`) and a person's own
///   launcher script (`bash run-agent.sh`) carry a word that is not a flag.
///
/// `-c` alone counts too (review w01-4: `-[!-]*c*` needs a letter before the
/// `c`), and `ps -ww` keeps a long command line whole, so a launcher whose
/// words after `-c` start with a dash, or that `ps` would cut right after
/// `-c`, is not read as a bare shell.
///
/// A `ps` or `display-message` that fails reads as "not a bare shell": the
/// guard never refuses on a reading it could not take.
pub(super) fn agent_exited_guard() -> String {
    format!(
        "pp=\"$(tmux display-message -p -t \"$t\" '#{{pane_pid}}' 2>/dev/null)\"; \
         if [ -n \"$pp\" ]; then set -f; set -- $(ps -ww -o tpgid= -o args= -p \"$pp\" 2>/dev/null || ps -o tpgid= -o args= -p \"$pp\" 2>/dev/null); set +f; \
         if [ \"${{1:-}}\" = \"$pp\" ]; then case \"${{2:-}}\" in *sh) shift 2; bare=1; \
         for a in \"$@\"; do case \"$a\" in -c|-[!-]*c*) bare=0 ;; -*) ;; *) bare=0 ;; esac; done; \
         if [ \"$bare\" = 1 ]; then exit {AGENT_EXITED_STATUS}; fi ;; esac; fi; fi; "
    )
}

/// What a typing script prints first, so a caller can tell an ssh failure
/// after the script started from one where nothing ran (review r5-03-2).
pub(super) const TYPING_MARK: &str = "fleet-typing";

/// PURE: whether `row`'s pane is known to have run an agent, so a bare shell
/// there means the agent exited. A `shell` session is meant to be typed
/// into, and so is a tmux session fleet only discovered and that never ran
/// an agent (no conversation bound to it): a person may well drive a plain
/// terminal from fleet.
pub(super) fn runs_an_agent(row: &crate::store::SessionRow) -> bool {
    row.kind != "shell"
        && !crate::store::has_no_pane(&row.kind)
        && (row.claude_session_id.is_some() || row.agent != crate::store::AGENT_CLAUDE)
}

/// [`build_send_script`], with the [`agent_exited_guard`] ahead of the paste
/// when `agent_guard` (a row that runs an agent, [`runs_an_agent`]). A
/// bare Enter is not guarded: it types nothing a shell could run.
pub fn build_send_script_guarded(
    tmux_name: &str,
    pane_id: Option<&str>,
    body: &str,
    buffer: &str,
    submit: bool,
    agent_guard: bool,
) -> String {
    use base64::Engine as _;
    let body = body.strip_suffix('\n').unwrap_or(body);
    let exact = quote(&crate::tmux::exact_pane(tmux_name));
    // See step 0 above: the body must arrive whole or not at all.
    let mut script = format!("set -o pipefail; t={exact}; ");
    if let Some(pane) = pane_id {
        let pane_q = quote(pane);
        let name_q = quote(tmux_name);
        script.push_str(&format!(
            "if [ \"$(tmux display-message -p -t {pane_q} '#{{session_name}}' 2>/dev/null)\" = {name_q} ]; then t={pane_q}; fi; "
        ));
    }
    // Out of copy mode first (review w37-1), or the paste arrives without
    // brackets and the Enter is eaten by the mode.
    script.push_str(&crate::tmux::leave_pane_mode("\"$t\""));
    script.push_str(&format!("printf %s {TYPING_MARK}; "));
    if body.is_empty() {
        if submit {
            script.push_str("tmux send-keys -t \"$t\" Enter");
        } else {
            // Nothing to type and nothing to press: a no-op that still
            // leaves the target-selection prefix as a syntactically valid
            // script.
            script.push(':');
        }
        return script;
    }
    if agent_guard {
        script.push_str(&agent_exited_guard());
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(body.as_bytes());
    let buf_q = quote(buffer);
    // Run twice, type once (review w09-4): ssh reruns a command whose
    // ControlMaster died under it, and the drop may have come after the
    // paste. The paste leaves this send's buffer name on the session
    // (`@fleet_sent`); a run that finds it there types nothing and says the
    // outcome is unknown. Best effort: a tmux that refuses the option types
    // as before.
    script.push_str(&format!(
        "if [ \"$(tmux show-options -v -t \"$t\" @fleet_sent 2>/dev/null)\" = {buf_q} ]; then exit {ALREADY_PASTED_STATUS}; fi; "
    ));
    script.push_str(&format!(
        "printf %s {} | base64 -d | tmux load-buffer -b {buf_q} - && tmux paste-buffer -p -d -b {buf_q} -t \"$t\" || {{ tmux delete-buffer -b {buf_q} 2>/dev/null; false; }}",
        quote(&b64)
    ));
    script.push_str(&format!(
        " && {{ tmux set-option -t \"$t\" @fleet_sent {buf_q} 2>/dev/null; true; }}"
    ));
    if submit {
        script.push_str(" && sleep 0.15 && tmux send-keys -t \"$t\" Enter");
    }
    script
}

pub(super) fn default_submit() -> bool {
    true
}

/// PURE: whether a sent body counts as a prompt worth recording (anything
/// but whitespace).
pub fn is_prompt(body: &str) -> bool {
    !body.trim().is_empty()
}

#[derive(Serialize, Deserialize)]
pub struct SendPromptArgs {
    pub host_alias: String,
    pub tmux_name: String,
    pub prompt: String,
    #[serde(default = "default_submit")]
    pub submit: bool,
    /// Mirrors `SendPromptParams.keys` for the hub wire (the hub-client
    /// route serialises this whole struct as the tool call's arguments) —
    /// this struct's own `send_prompt` acts on it too, exactly like the MCP
    /// tool: `Enter` | `Escape` | `C-c` presses that key instead of typing
    /// `prompt`, which must be empty alongside it. The desktop has no
    /// `keys` UI yet; a phone (via the MCP tool) or a hub-routed call is
    /// what sets this today.
    #[serde(default)]
    pub keys: Option<String>,
    /// Mirrors `SendPromptParams.expect`: with `keys`, the dialog the answer
    /// is for — pressed only while the pane still shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<super::ExpectDialog>,
    /// Mirrors `SendPromptParams.client_msg_id` for the hub wire: a paired
    /// desktop's outbox makes one per message and keeps it across Retry, so
    /// a hub that typed the prompt and lost the answer replays its first
    /// result instead of typing it again (review r4 w09-2). A standalone
    /// send ignores it: there is no lost answer between the window and its
    /// own backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_msg_id: Option<String>,
}

/// The wall clock of one typing script, local or over ssh. A typing runs
/// in the session's typing lane, so a tmux call that never returns must
/// not hold the lane (and every later send into the session) forever.
const TMUX_SCRIPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// `bash -c script` on this machine, killed after `timeout`. A timeout is
/// `E_TIMEOUT` ([`codes::may_have_run`]): the paste may have landed, so the
/// idle moment it claimed stays claimed.
async fn run_local_script(
    script: &str,
    timeout: std::time::Duration,
) -> Result<std::process::Output, IpcError> {
    let mut cmd = crate::proc::command("bash");
    cmd.args(["-c", script]).kill_on_drop(true);
    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(out) => out.map_err(|e| IpcError::new(codes::E_TMUX, format!("spawn bash: {e}"))),
        Err(_) => Err(IpcError::new(
            codes::E_TIMEOUT,
            format!("local tmux did not answer within {}s", timeout.as_secs()),
        )),
    }
}

/// Run `script` as one tmux invocation on `host_alias`: locally via
/// `bash -c` for `local` (after `ensure_local_allowed`), else over ssh via
/// `bash -lc '<quoted script>'`. `Ok(())` on a zero exit; `E_TMUX` (the
/// process's stderr) otherwise. Shared by [`send_prompt_inner`] (literal
/// text, then an optional Enter) and [`send_keys`] (one named key) — the two
/// `send_prompt` delivery paths differ only in the script they build and
/// what they record afterward, not in how the script reaches the pane.
/// Validating `host_alias` / `tmux_name` is the caller's job — both callers
/// do it (`crate::validate::host_alias` / `tmux_name_addressable`) before
/// building the script this runs.
pub(super) async fn run_tmux_script(
    host_alias: &str,
    ssh: &dyn crate::ssh::SshExec,
    script: &str,
) -> Result<(), IpcError> {
    let out = if host_alias == "local" {
        crate::service::hub::ensure_local_allowed(host_alias)?;
        run_local_script(script, TMUX_SCRIPT_TIMEOUT).await?
    } else {
        ssh.run(
            host_alias,
            &["bash", "-lc", &quote(script)],
            TMUX_SCRIPT_TIMEOUT,
        )
        .await?
    };
    if out.status.code() == Some(AGENT_EXITED_STATUS) {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            "the agent in this session has exited, so the prompt was not typed into its \
             shell, force or not; use Restart, or type into the shell in the terminal",
        )
        .with_details(serde_json::json!({ (AGENT_EXITED_DETAIL): true })));
    }
    // Cut off part-way (review w09-4): the script was run again after its
    // paste, or ssh lost a connection it had made. Either way the body may
    // be in the pane, so the code is one `codes::may_have_run` knows: the
    // callers neither type it again nor report "nothing typed".
    if out.status.code() == Some(ALREADY_PASTED_STATUS) {
        return Err(IpcError::new(
            codes::E_SSH_TIMEOUT,
            "the connection dropped while typing; the prompt was pasted and may not have been \
             submitted",
        ));
    }
    if host_alias != "local" && dropped_mid_run(&out) {
        return Err(IpcError::new(
            codes::E_SSH_TIMEOUT,
            format!(
                "the connection dropped while typing; the prompt may have been typed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    // ssh exiting 255 without the typing mark: a transport failure, not a
    // tmux one, and nothing was typed. The mark is the authority here, so
    // the code is `E_SSH` whatever `host_unreached` read in ssh's words:
    // callers retry it rather than report "may have been typed" (reviews
    // r5-03-2, w48-2).
    if host_alias != "local" {
        if let Some(mut e) = crate::ssh::host_unreached(host_alias, &out) {
            e.code = codes::E_SSH.to_string();
            return Err(e);
        }
    }
    if !out.status.success() {
        return Err(IpcError::new(
            codes::E_TMUX,
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// PURE: whether ssh itself failed (exit 255) AFTER the typing script had
/// started, so the body may be in the pane: the script's own first output
/// ([`TYPING_MARK`]) came back. Without it nothing ran (a refused or reset
/// connection, a failed login, a bad ssh config), and the failure stays a
/// plain one the callers retry (review r5-03-2).
pub(super) fn dropped_mid_run(out: &std::process::Output) -> bool {
    out.status.code() == Some(255) && String::from_utf8_lossy(&out.stdout).contains(TYPING_MARK)
}

/// Who composed a prompt fleet delivers: it decides whether the prompt may
/// name a still-unnamed session (UX-05) and whether it counts as a person
/// using the session (work graph M7: a touch un-archives the session's
/// work and grants it the tidy planner's one-hour protection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    /// A person's (or the operator's) own prompt: may name the session,
    /// and touches it.
    Person,
    /// A person's prompt that must not name the session — a broadcast,
    /// where one body would stamp the same name onto every target row, or
    /// a review seed — but still a person using it: touches.
    Unlabeled,
    /// Fleet's own words (safe-kill instructions, an inbox delivery nudge,
    /// a peer's wake nudge, an agent handover request): neither names nor
    /// touches. A done session a chatty peer keeps nudging must still
    /// reach tidy.
    Fleet,
}

impl Origin {
    /// May this prompt give a still-unnamed session its sidebar label?
    fn names(self) -> bool {
        self == Origin::Person
    }
    /// Is this a person using the session (a touch, work graph M7)?
    fn touches(self) -> bool {
        self != Origin::Fleet
    }
}

/// Deliver one prompt into a session's REPL.
///
/// `origin` says who composed the prompt: see [`Origin`] for what fleet's
/// own prompts (safe-kill, inbox delivery, a peer's wake) must not do.
pub(super) async fn send_prompt_inner(
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
    host_alias: &str,
    tmux_name: &str,
    prompt: &str,
    submit: bool,
    origin: Origin,
) -> Result<(), IpcError> {
    crate::validate::host_alias(host_alias)?;
    crate::validate::tmux_name_addressable(tmux_name)?;
    let body = normalize_prompt_body(prompt)?;
    // The pane Claude runs in, when reconcile or a hook has told us. Lock,
    // read, unlock — never across the send.
    let (pane_id, agent_row) = {
        let s = lock(store)?;
        match s.get_session(tmux_name, host_alias)? {
            Some(r) => {
                let agent = runs_an_agent(&r);
                (r.context.tmux_pane_id, agent)
            }
            None => (None, false),
        }
    };
    let buffer = format!("fleet-{}", uuid::Uuid::new_v4().simple());
    // A pane that ran an agent must still hold it (review w09-1).
    let script = build_send_script_guarded(
        tmux_name,
        pane_id.as_deref(),
        &body,
        &buffer,
        submit,
        agent_row,
    );
    // The work loop guard (`work::detect::loop_guard`) tells fleet's own
    // prompt from the person's by comparing the UserPromptSubmit hook's text
    // with `last_prompt`, and Claude Code fires that hook the moment Enter
    // lands in the pane — before the send below has returned. So the stamp
    // goes on FIRST, under the lock, and comes off again when the send
    // fails: a prompt that never landed is not remembered as sent.
    let prior = if is_prompt(&body) {
        stamp_last_prompt_ahead(store, host_alias, tmux_name, &body)
    } else {
        None
    };
    if let Err(e) = run_tmux_script(host_alias, ssh.as_ref(), &script).await {
        if let Some((id, previous)) = prior {
            if let Ok(s) = lock(store) {
                if let Err(e) = s.restore_last_prompt(id, previous.as_deref()) {
                    tracing::warn!(
                        host = %host_alias,
                        session = %tmux_name,
                        error = %e,
                        "[prompt] restore_last_prompt failed"
                    );
                }
            }
        }
        return Err(e);
    }
    // Task G: record the prompt on the session's timeline (detail truncated to
    // ~120 chars). Append-only + best-effort: never fail the send on this.
    // A bare Enter (empty body: the Conversation tab's "Press Enter" chip
    // for a stuck session) is a key press, not a prompt: nothing to record,
    // and it must not blank the row's last_prompt.
    if is_prompt(&body) {
        record_session_event(store, host_alias, tmux_name, "prompt_sent", {
            // What was DELIVERED keeps the untrusted marker; what fleet records
            // does not (D8 / Q2). The marker line alone is ~77 chars, so without
            // this the 120-char detail is almost entirely marker.
            let truncated: String = crate::mcp::guard::strip_marker(&body)
                .chars()
                .take(120)
                .collect();
            Some(truncated)
        });
        record_prompt_outcome(store, host_alias, tmux_name, &body, origin.names());
        // A person's prompt is a touch (work graph M7), also where no hook
        // reports it. Fleet's own prompts are not: a peer's wake nudge or
        // the safe-kill instructions must not keep a done session out of
        // tidy (the hook's own touch, `touch_for_prompt`, is unchanged).
        if origin.touches() {
            if let Ok(s) = lock(store) {
                if let Err(e) = s.touch_session_by_name(host_alias, tmux_name) {
                    tracing::debug!(error = %e.message, "[work] touch after a prompt failed");
                }
            }
        }
    }
    Ok(())
}

/// Press a single named key in a session's REPL — the `send_prompt { keys }`
/// path. Unlike [`send_prompt_inner`], this is never marked (a key is not
/// text) and never records a `prompt_sent` event or touches `last_prompt`;
/// it records a `keys_sent` timeline event instead, whose detail is the key
/// name (`"Enter"` / `"Escape"` / `"C-c"`).
pub async fn send_keys(
    host_alias: &str,
    tmux_name: &str,
    key: crate::tmux::NamedKey,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<(), IpcError> {
    send_keys_via(host_alias, tmux_name, key, store, ssh.as_ref()).await
}

/// [`send_keys`] over any [`crate::ssh::SshExec`] (a test's fake).
pub(crate) async fn send_keys_via(
    host_alias: &str,
    tmux_name: &str,
    key: crate::tmux::NamedKey,
    store: &Mutex<Store>,
    ssh: &dyn crate::ssh::SshExec,
) -> Result<(), IpcError> {
    crate::validate::host_alias(host_alias)?;
    crate::validate::tmux_name_addressable(tmux_name)?;
    // Enter into the folder-trust dialog picks its yes row, never the
    // focused `No, exit` (w06-1): the phone's trust card sends this key.
    let routed = if key == crate::tmux::NamedKey::Enter {
        crate::service::playbooks::enter_answers_trust(store, ssh, host_alias, tmux_name).await
    } else {
        None
    };
    match routed {
        Some(answered) => answered?,
        None => {
            let script = crate::tmux::send_named_key(tmux_name, key);
            run_tmux_script(host_alias, ssh, &script).await?;
        }
    }
    record_session_event(
        store,
        host_alias,
        tmux_name,
        "keys_sent",
        Some(key.tmux_name().to_string()),
    );
    Ok(())
}

/// `send_prompt { prompt: "", submit: true }`'s trust routing: into the
/// folder-trust dialog the bare Enter answers yes and is recorded as a
/// `keys_sent` Enter; `None` leaves the caller to type its Enter.
pub(crate) async fn bare_enter_answers_trust(
    store: &Mutex<Store>,
    ssh: &dyn crate::ssh::SshExec,
    host_alias: &str,
    tmux_name: &str,
) -> Option<Result<(), IpcError>> {
    let answered =
        crate::service::playbooks::enter_answers_trust(store, ssh, host_alias, tmux_name).await?;
    if answered.is_ok() {
        record_session_event(
            store,
            host_alias,
            tmux_name,
            "keys_sent",
            Some(crate::tmux::NamedKey::Enter.tmux_name().to_string()),
        );
    }
    Some(answered)
}

/// Opening words that are an acknowledgement, never a task. Rejected only
/// as the FIRST word of a prompt: inside a sentence ("push the release
/// branch") the same word is informative. Nudges that are a single word
/// (`push`, `go`, `done`, `retry`) are rejected by [`LABEL_MIN_WORDS`]
/// instead.
const LABEL_STOP_FIRST_WORD: &[&str] = &[
    "yes",
    "yeah",
    "yep",
    "y",
    "no",
    "nope",
    "nah",
    "ok",
    "okay",
    "k",
    "kk",
    "sure",
    "thanks",
    "thank",
    "hi",
    "hello",
    "continue",
    "ano",
    "áno",
    "hej",
    "nie",
    "dobre",
    "dakujem",
    "ďakujem",
    "pokracuj",
    "pokračuj",
];
/// Prefixes that mark a line as a command or a machine-written header, not a
/// task: `/clear` (slash command), `!ls` (bash mode), `#note` (memory),
/// `[msg #42 from …]` (fleet's own message header), `<tag>` / `>` (harness).
const LABEL_REJECT_PREFIXES: &[char] = &['/', '!', '#', '[', '<', '>'];
const LABEL_MIN_WORDS: usize = 3;
const LABEL_MAX_WORDS: usize = 5;
const LABEL_MAX_CHARS: usize = 80;

/// Reduce a prompt to at most [`LABEL_MAX_WORDS`] lowercase alphanumeric
/// words. Shared by [`label_from_prompt`] and the legacy reducer.
fn label_words(line: &str) -> Vec<String> {
    line.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

fn join_label(words: &[String]) -> String {
    words
        .iter()
        .take(LABEL_MAX_WORDS)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(LABEL_MAX_CHARS)
        .collect()
}

/// PURE: derive a default sidebar label from a prompt (PROD-4), or `None`
/// when the prompt is a command, a machine-written header, an
/// acknowledgement, or too short to describe work.
///
/// `None` is the load-bearing case: the row then keeps its deterministic
/// branch-derived default, stays `replaceable`, and the NEXT real prompt
/// names it. That is why `/clear` from a Conversation quick-action chip and
/// a bare `yes` no longer freeze a session's label (UX-05).
///
/// Callers must have stripped the untrusted MCP marker first.
pub fn label_from_prompt(prompt: &str) -> Option<String> {
    // A multi-line prompt is judged by its opening line — the same text the
    // sidebar's prompt preview shows.
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty())?;
    if line.starts_with(LABEL_REJECT_PREFIXES) {
        return None;
    }
    let words = label_words(line);
    // A prompt with no letter at all (`2`, `👍`) names nothing.
    if !words.iter().any(|w| w.chars().any(char::is_alphabetic)) {
        return None;
    }
    if words
        .first()
        .is_some_and(|w| LABEL_STOP_FIRST_WORD.contains(&w.as_str()))
    {
        return None;
    }
    if words.len() < LABEL_MIN_WORDS {
        return None;
    }
    Some(join_label(&words))
}

/// The pre-UX-05 rule: the first five words of the WHOLE prompt, with no
/// filter. Kept for one purpose only — recognising a label this app derived
/// under the old rule, so [`record_prompt_outcome`] may replace it once.
fn legacy_label_from_prompt(prompt: &str) -> Option<String> {
    let words = label_words(prompt);
    if words.is_empty() {
        return None;
    }
    Some(join_label(&words))
}

/// PURE: whether `current` is a name this app DERIVED under the pre-UX-05
/// rule and the current rule would refuse to produce — junk (`yes`, `clear`,
/// `push`, `ok do it`) that the next real prompt may replace once.
///
/// Keyed on the NAME, never on the row's stored `last_prompt`: that field is
/// stamped unconditionally by every send, so a `last_prompt`-based test was
/// only ever one prompt wide. `yes`, then `ok`, then a real prompt left the
/// row called `yes` forever — which is exactly the population this heal was
/// written for (round 20, F8).
///
/// Two conditions, and the first is the one that keeps a human's label:
///
///  - the name is in the exact form the reducer produces — lowercase,
///    alphanumeric words, single-spaced, at most [`LABEL_MAX_WORDS`] of them.
///    `PR review`, `My label`, `auth-flow v2` are not, so they are never
///    replaceable;
///  - AND its shape is one the reducer only ever produced out of junk: a
///    single word (`clear` from `/clear`, `push`, `yes`) or an
///    acknowledgement as the first word (`yes do it`). A name of two or more
///    ordinary words (`code review`) is left alone — an agent's
///    `set_friendly_name("code review")` must survive the user then typing
///    that same phrase as a prompt, which the previous `last_prompt`
///    comparison did not manage.
///
/// The residue: a lowercase single word a human chose (`reviewer`) cannot be
/// told apart from `push`, so one labelling prompt may rename it. The store
/// records no "who named this" bit and a migration for one was rejected, so
/// that is the accepted cost of healing the rows already out there.
fn is_derived_junk_name(current: &str) -> bool {
    // Not its own canonical reduction → a human or the in-session agent
    // typed it; the reducer could not have produced this string.
    if legacy_label_from_prompt(current).as_deref() != Some(current) {
        return false;
    }
    let words = label_words(current);
    words.len() == 1
        || words
            .first()
            .is_some_and(|w| LABEL_STOP_FIRST_WORD.contains(&w.as_str()))
}

/// Stamp `last_prompt` BEFORE the send (see [`send_prompt_inner`]): the
/// loop guard must already see the prompt when the UserPromptSubmit hook
/// arrives. Returns the row id and the value it replaced, for the rollback
/// when the send fails; `None` when there is no row (nothing was stamped).
/// Best-effort like [`record_prompt_outcome`], which stamps the same value
/// again after the send.
fn stamp_last_prompt_ahead(
    store: &Mutex<Store>,
    host_alias: &str,
    tmux_name: &str,
    prompt: &str,
) -> Option<(i64, Option<String>)> {
    let prompt = crate::mcp::guard::strip_marker(prompt);
    let s = lock(store).ok()?;
    let row = s.get_session(tmux_name, host_alias).ok().flatten()?;
    match s.set_last_prompt(row.id, prompt) {
        Ok(_) => Some((row.id, row.last_prompt)),
        Err(e) => {
            tracing::warn!(
                host = %host_alias,
                session = %tmux_name,
                error = %e,
                "[prompt] set_last_prompt (ahead of the send) failed"
            );
            None
        }
    }
}

/// Post-send bookkeeping (PROD-4 / PROD-5): stamp `last_prompt`, and give a
/// still-unnamed session a default friendly name derived from the prompt.
/// Best-effort: every failure is logged and swallowed — the prompt already
/// landed in the pane.
pub(super) fn record_prompt_outcome(
    store: &Mutex<Store>,
    host_alias: &str,
    tmux_name: &str,
    prompt: &str,
    label: bool,
) {
    // An MCP-delivered prompt arrives with the untrusted marker as its first
    // line. The session was shown it; `last_prompt` and the derived label must
    // not be it (D8 / Q2). Stripped once here, so both the Tauri and the MCP
    // path are covered and `mcp/tools.rs` needs no change.
    let prompt = crate::mcp::guard::strip_marker(prompt);
    let Ok(s) = store.lock() else {
        tracing::error!(
            host = %host_alias,
            session = %tmux_name,
            "[prompt] store mutex poisoned recording the outcome"
        );
        return;
    };
    let row = match s.get_session(tmux_name, host_alias) {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(
                host = %host_alias,
                session = %tmux_name,
                error = %e,
                "[prompt] lookup failed"
            );
            return;
        }
    };
    if let Err(e) = s.set_last_prompt(row.id, prompt) {
        // Never the prompt text itself: identifiers only.
        tracing::warn!(
            host = %host_alias,
            session = %tmux_name,
            error = %e,
            "[prompt] set_last_prompt failed"
        );
    }
    // A `/model <x>` or `/effort <x>` becomes the session's own, so a later
    // recreate / restart launches with it (`recreate_pane_command`).
    // The session's agent decides which lines switch it (12.1).
    let agent = (!crate::store::has_no_pane(&row.kind))
        .then(|| crate::agent_adapter::for_session(&row.kind, Some(&row.agent)))
        .flatten();
    if let Some(agent) = agent {
        use crate::agent_adapter::LaunchSwitch;
        let stored = match agent.launch_switch(prompt) {
            Some(LaunchSwitch::Model(m)) => s.set_session_launch_model(row.id, m),
            Some(LaunchSwitch::Effort(e)) => s.set_session_effort(row.id, e),
            None => Ok(()),
        };
        if let Err(e) = stored {
            tracing::warn!(
                host = %host_alias,
                session = %tmux_name,
                error = %e,
                "[prompt] storing the launch option failed"
            );
        }
    }
    // The prompt-derived label replaces NO name, the deterministic
    // branch-derived default every fleet-created session starts with, or a
    // name the PRE-UX-05 rule derived and the current rule would reject
    // (`yes`, `clear`, `push`). A label a human or the in-session agent
    // chose (set_friendly_name) stays — `is_derived_junk_name` documents
    // what keeps it, and why the test is on the name rather than on the
    // row's `last_prompt`.
    let replaceable = match &row.friendly_name {
        None => true,
        Some(current) => {
            s.default_friendly_name(row.id).ok().flatten().as_deref() == Some(current.as_str())
                || is_derived_junk_name(current)
        }
    };
    if label && replaceable {
        if let Some(name) = label_from_prompt(prompt) {
            if let Err(e) = s.set_friendly_name(host_alias, tmux_name, Some(&name)) {
                tracing::warn!(
                    host = %host_alias,
                    session = %tmux_name,
                    error = %e,
                    "[prompt] setting the default friendly_name failed"
                );
            }
        }
    }
}

/// Append one event to a session's timeline, resolving the row by
/// (tmux_name, host). Best-effort: every failure (lock poisoned, row missing,
/// SQL error) is logged and swallowed so it can never block the mutation that
/// produced the event. Shared by send_prompt / kill / recreate. (Task G;
/// reconcile uses an inlined variant because it already holds the lock.)
pub(super) fn record_session_event(
    store: &Mutex<Store>,
    host_alias: &str,
    tmux_name: &str,
    kind: &str,
    detail: Option<String>,
) {
    let s = match store.lock() {
        Ok(s) => s,
        Err(_) => {
            tracing::error!(
                kind,
                host = %host_alias,
                session = %tmux_name,
                "[event] store mutex poisoned recording an event"
            );
            return;
        }
    };
    match s.get_session(tmux_name, host_alias) {
        Ok(Some(row)) => {
            if let Err(e) = s.insert_session_event(row.id, kind, detail.as_deref()) {
                tracing::warn!(
                    kind,
                    host = %host_alias,
                    session = %tmux_name,
                    error = %e,
                    "[event] insert failed"
                );
            }
        }
        Ok(None) => {} // no row yet (e.g. brand-new session) — nothing to attach to
        Err(e) => tracing::warn!(
            kind,
            host = %host_alias,
            session = %tmux_name,
            error = %e,
            "[event] lookup failed"
        ),
    }
}

/// PARITY with `mcp::tools::messaging::send_prompt` (the MCP tool):
/// `args.keys`, when set, presses that key via [`send_keys`] instead of
/// typing `args.prompt` — a hub-routed desktop and a standalone one must
/// behave the same way, and this is the function `commands::sessions::
/// routed::send_prompt`'s standalone (`backend.hub() == None`) branch calls
/// directly (the hub-routed branch instead ships the whole `args` struct
/// over the wire to the hub's own MCP tool, which does this same check).
pub async fn send_prompt(
    args: SendPromptArgs,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<(), IpcError> {
    if let Some(k) = args.keys.as_deref() {
        let key = crate::tmux::NamedKey::parse(k).ok_or_else(|| {
            IpcError::new(
                codes::E_VALIDATE,
                format!(
                    "keys must be {}, not {k:?}",
                    crate::tmux::NamedKey::VOCABULARY
                ),
            )
        })?;
        if !args.prompt.is_empty() {
            return Err(IpcError::new(
                codes::E_VALIDATE,
                "keys and a non-empty prompt cannot be sent together",
            ));
        }
        if let Some(expect) = &args.expect {
            let id = {
                let s = crate::ipc_error::lock(store)?;
                s.find_sessions_by_tmux_name(&args.tmux_name, Some(&args.host_alias))?
                    .first()
                    .map(|r| r.id)
            }
            .ok_or_else(|| {
                IpcError::new(
                    codes::E_NOTFOUND,
                    format!("session {} not found", args.tmux_name),
                )
            })?;
            // Check and press in the typing lane (review w24-4).
            let _lane = super::deferred::typing_lane(store, id).await;
            super::check_expected_dialog(store, ssh, id, expect, key).await?;
            return send_keys(&args.host_alias, &args.tmux_name, key, store, ssh).await;
        }
        return send_keys(&args.host_alias, &args.tmux_name, key, store, ssh).await;
    }
    // An empty prompt is a bare Enter, and into the folder-trust dialog it
    // answers yes the way `keys: "Enter"` does ([`send_keys`]).
    if args.prompt.is_empty() && args.submit {
        crate::validate::host_alias(&args.host_alias)?;
        crate::validate::tmux_name_addressable(&args.tmux_name)?;
        if let Some(answered) =
            bare_enter_answers_trust(store, ssh.as_ref(), &args.host_alias, &args.tmux_name).await
        {
            return answered;
        }
    }
    send_prompt_inner(
        store,
        ssh,
        &args.host_alias,
        &args.tmux_name,
        &args.prompt,
        args.submit,
        Origin::Person,
    )
    .await
}

/// [`send_prompt`] for a caller that holds nothing yet: a standalone
/// desktop's composer (review w09-5). One typing at a time into the pane, as
/// on a hub: a submitted prompt claims the session's idle moment in its
/// typing lane ([`super::deferred::send_direct`]) and staged text takes the
/// lane alone, so this send cannot land between a queued prompt's paste and
/// its Enter. A key press or a bare Enter goes straight through, as there.
///
/// Never call it from inside `send_direct` or with the lane held (the hub
/// tool and the orchestrator call [`send_prompt`] there): the lane is not
/// re-entrant.
pub async fn send_prompt_in_lane(
    args: SendPromptArgs,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<(), IpcError> {
    if args.keys.is_some() || args.prompt.is_empty() {
        return send_prompt(args, store, ssh).await;
    }
    crate::validate::host_alias(&args.host_alias)?;
    crate::validate::tmux_name_addressable(&args.tmux_name)?;
    let row = lock(store)?.get_session(&args.tmux_name, &args.host_alias)?;
    let Some(row) = row else {
        return send_prompt(args, store, ssh).await;
    };
    if args.submit {
        let body = normalize_prompt_body(&args.prompt)?;
        super::deferred::send_direct(store, &row, &body, |_| send_prompt(args, store, ssh))
            .await
            .map(|_| ())
    } else {
        let _lane = super::deferred::typing_lane(store, row.id).await;
        send_prompt(args, store, ssh).await
    }
}

/// Deliver a prompt fleet itself composed (safe-kill instructions, an inbox
/// message header, a peer's wake nudge) into a session's REPL. Identical to
/// [`send_prompt`] but it never names the session — the body describes
/// fleet's request, not the user's work (UX-05) — and it never touches it:
/// only a person's prompt un-archives the session's work or protects it
/// from tidy ([`Origin::Fleet`]).
pub async fn send_system_prompt(
    host_alias: &str,
    tmux_name: &str,
    prompt: &str,
    submit: bool,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<(), IpcError> {
    send_prompt_inner(
        store,
        ssh,
        host_alias,
        tmux_name,
        prompt,
        submit,
        Origin::Fleet,
    )
    .await
}

/// [`send_system_prompt`] in the session's typing lane (review w32-1), for
/// a caller that does not hold it already: a fleet reminder, a nudge or a
/// message header never lands inside, or glued onto, a queued prompt's
/// paste-then-Enter. Checked again on the row read in the lane: a session
/// at a dialog or stuck, or one being moved (review w44-5: a turn typed
/// into the source during the carry forks it), is refused
/// (`E_INVALID_STATE`), since Enter would answer the dialog. A caller
/// already in the lane (inside `deferred::send_direct`) calls
/// [`send_system_prompt`] itself.
pub async fn send_system_prompt_in_lane(
    host_alias: &str,
    tmux_name: &str,
    prompt: &str,
    submit: bool,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<(), IpcError> {
    match send_system_prompt_in_lane_unless_busy(host_alias, tmux_name, prompt, submit, store, ssh)
        .await?
    {
        LaneSend::Sent => Ok(()),
        LaneSend::NotNow(e) => Err(e),
    }
}

/// What [`send_system_prompt_in_lane_unless_busy`] did.
#[derive(Debug)]
pub enum LaneSend {
    Sent,
    /// Nothing was typed, for a reason that passes (a dialog, a stuck
    /// session, a move in flight): the `E_INVALID_STATE` refusal
    /// [`send_system_prompt_in_lane`] returns. A caller that retries on a
    /// later pass treats it as "not now" rather than a failure (review
    /// w44-4).
    NotNow(IpcError),
}

/// [`send_system_prompt_in_lane`], telling a refusal that passes apart from
/// a failure.
pub async fn send_system_prompt_in_lane_unless_busy(
    host_alias: &str,
    tmux_name: &str,
    prompt: &str,
    submit: bool,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<LaneSend, IpcError> {
    let id = crate::ipc_error::lock(store)?
        .get_session(tmux_name, host_alias)?
        .map(|r| r.id)
        .ok_or_else(|| {
            IpcError::new(
                codes::E_NOTFOUND,
                format!("session {tmux_name} not found on {host_alias}"),
            )
        })?;
    let _lane = super::deferred::typing_lane(store, id).await;
    if let Some(e) = lane_refusal(store, id, tmux_name, submit)? {
        return Ok(LaneSend::NotNow(e));
    }
    send_system_prompt(host_alias, tmux_name, prompt, submit, store, ssh).await?;
    Ok(LaneSend::Sent)
}

/// Why nothing may be typed into session `id` now, read in its lane.
fn lane_refusal(
    store: &Mutex<Store>,
    id: i64,
    tmux_name: &str,
    submit: bool,
) -> Result<Option<IpcError>, IpcError> {
    if crate::service::move_session::move_in_flight(store, id) {
        return Ok(Some(IpcError::new(
            codes::E_INVALID_STATE,
            format!("session {tmux_name} is being moved; nothing was typed"),
        )));
    }
    if let Some(row) = crate::ipc_error::lock(store)?.get_session_by_id(id)? {
        if submit && (row.claude_status.as_deref() == Some("blocked") || row.stuck_kind.is_some()) {
            return Ok(Some(IpcError::new(
                codes::E_INVALID_STATE,
                format!(
                    "session {tmux_name} is waiting on {}; nothing was typed",
                    row.stuck_kind.as_deref().unwrap_or("a dialog")
                ),
            )));
        }
    }
    Ok(None)
}

// --- broadcast_prompt (fan-out to matching work sessions) ------------------

/// Filter narrowing which work sessions a broadcast targets. Any field left
/// `None` is not constrained. `status` compares against a session's
/// `claude_status`.
///
/// **Deliberately not `Default`.** The person half below has no value that
/// means "everybody", so there is no safe field to default it to: a
/// `#[derive(Default)]` on this struct would make `..Default::default()` —
/// the spelling every construction site reaches for — mean *every session in
/// the fleet*, and a mis-threaded or dropped `view` would then widen the
/// fan-out silently instead of failing to compile. `BroadcastFilter::internal`
/// is the named form for the hub's own callers.
#[derive(Debug, Clone)]
pub struct BroadcastFilter {
    pub host: Option<String>,
    pub project_id: Option<i64>,
    pub status: Option<String>,
    /// Multi-user M1 (T7): WHO is broadcasting. A fan-out reaches only the
    /// sessions that caller could have prompted one at a time — the owner's
    /// own, and the ones they hold a `drive` grant on.
    ///
    /// Not an `Option`: the hub's own readers say so by name
    /// ([`crate::service::view_scope::ViewScope::internal`]), and every other
    /// construction site has to produce a real caller's scope or fail to
    /// compile. It was an `Option<ViewScope>` whose `None` meant "every
    /// session", with one production site setting it and no test covering the
    /// wiring — a fence that could not fail.
    pub view: crate::service::view_scope::ViewScope,
}

impl BroadcastFilter {
    /// The hub's OWN fan-out: no filters, and the hub's own reader.
    ///
    /// Named rather than derived, so that "whose broadcast is this?" is a
    /// question every construction site answers out loud. The only callers
    /// are the ones spec §3.3 keeps unscoped (a tick, a playbook) and the
    /// tests of the pure selector.
    pub fn internal() -> Self {
        BroadcastFilter {
            host: None,
            project_id: None,
            status: None,
            view: crate::service::view_scope::ViewScope::internal(),
        }
    }
}

/// PURE selector: pick the session ids a broadcast should target.
///
/// Rules:
///   - only `kind == "work"` sessions are eligible;
///   - the host/project_id/status filters are applied only when set
///     (status compares against `claude_status`);
///   - the controller `(host_alias, tmux_name)`, when known, is excluded so a
///     broadcast never fans back into the session driving it.
///   - the operator session `(host_alias, tmux_name)`, when recorded, is
///     excluded so a fan-out never prompts the UX agent that may have sent it.
///   - multi-user M1 (T7): a session the broadcaster could not have
///     prompted one at a time is not reached by the fan-out either. The
///     predicate is `ViewScope::may_drive` — the same one `send_prompt`
///     answers — because a broadcast IS `send_prompt`, fanned out, and
///     refusing it to a driver while allowing the single call would be
///     theatre (spec §4.3, invariant 5's closing paragraph). A row the
///     scope cannot see at all fails `may_drive` first, so the privacy case
///     needs no clause of its own. The ORG filter work graph M5 kept beside
///     it (`BroadcastFilter.scope`, D7) is gone with T10: `may_drive` opens
///     with `sees_session_row`, which opens with the org boundary and whose
///     host arm refuses another host's row outright, so the field was a
///     second copy of an answer this predicate already gives — and an
///     `Option` one, which is the shape that cannot fail loudly.
pub fn select_targets(
    sessions: &[SessionRow],
    f: &BroadcastFilter,
    controller: Option<&(String, String)>,
    operator: Option<&(String, String)>,
) -> Vec<i64> {
    sessions
        .iter()
        .filter(|s| s.kind == "work")
        // Never fan Enter into a dialog: a blocked or stuck session is
        // skipped unless the operator's status filter asks for exactly that.
        .filter(|s| {
            f.status.as_deref() == Some("blocked")
                || (s.claude_status.as_deref() != Some("blocked") && s.stuck_kind.is_none())
        })
        .filter(|s| f.view.may_drive(s))
        .filter(|s| match &f.host {
            Some(h) => &s.host_alias == h,
            None => true,
        })
        .filter(|s| match f.project_id {
            Some(pid) => s.project_id == Some(pid),
            None => true,
        })
        .filter(|s| match &f.status {
            Some(st) => s.claude_status.as_deref() == Some(st.as_str()),
            None => true,
        })
        .filter(|s| match controller {
            Some((host, tmux)) => !(&s.host_alias == host && &s.tmux_name == tmux),
            None => true,
        })
        .filter(|s| match operator {
            Some((host, tmux)) => !(&s.host_alias == host && &s.tmux_name == tmux),
            None => true,
        })
        .map(|s| s.id)
        .collect()
}

/// Per-session outcome of a broadcast.
#[derive(serde::Serialize)]
pub struct BroadcastResult {
    pub session_id: i64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Serializable summary returned by [`broadcast_prompt`].
#[derive(serde::Serialize)]
pub struct BroadcastSummary {
    pub sent: u32,
    pub failed: u32,
    pub results: Vec<BroadcastResult>,
}

/// Where ONE broadcast delivery is going, resolved from the session ID at the
/// moment of delivery and re-gated there (multi-user M1, the T7 review).
///
/// **Why this is a function and not two lines in the loop.** The gate and the
/// action had different subjects: [`select_targets`] judged rows in a snapshot
/// read once, and delivery named a `(host_alias, tmux_name)` pair — a
/// REUSABLE identifier — one SSH round trip at a time. A session killed and
/// re-created under the same tmux name mid-fan-out is a different session,
/// possibly another person's, and the prompt would have landed in it on the
/// authority of a judgement made about the dead one. Resolving the id again
/// here makes the delivery's subject the same row the gate's answer is about,
/// and returns the host and name THAT row carries now.
///
/// What it deliberately does not re-read is the SCOPE (the grant set, read
/// once per request at the tool layer): that is the same freshness a
/// single-target `send_prompt` has, and a broadcast is `send_prompt` fanned
/// out, not a stricter thing.
pub(crate) fn delivery_target(
    store: &Mutex<Store>,
    view: &crate::service::view_scope::ViewScope,
    sid: i64,
) -> Result<(String, String), IpcError> {
    let fresh = {
        let s = lock(store)?;
        s.get_session_by_id(sid)?
    };
    match fresh {
        Some(row) if view.may_drive(&row) => Ok((row.host_alias, row.tmux_name)),
        Some(_) => Err(IpcError::new(
            codes::E_FORBIDDEN,
            format!("session {sid} is no longer yours to drive; nothing was sent to it"),
        )),
        None => Err(IpcError::new(
            codes::E_NOTFOUND,
            format!("session {sid} is gone; nothing was sent to it"),
        )),
    }
}

/// Fan the same `prompt` out to every work session matching `filter`,
/// excluding the controller. Resolves targets via [`select_targets`] (reading
/// the controller from the store), then delivers via the existing
/// [`send_prompt`] per target, collecting one result each.
///
/// **The target list is a list of IDs, and every delivery re-reads its row.**
/// [`select_targets`] is pure and judges a snapshot; delivery is one SSH round
/// trip per target, so by the time the fifth one is sent the snapshot can be
/// minutes old. The loop below therefore re-resolves each id and re-asks
/// `may_drive` before it sends, and sends to the host and tmux name that came
/// back — the comment there has the reasoning.
///
/// `submit` mirrors `send_prompt`'s submit semantics (Enter after the literal
/// text). It is threaded through for API parity; the current delivery path
/// always submits, so today it is accepted and ignored when `true` (the
/// default). It is kept in the signature so a future no-submit `send_prompt`
/// can wire straight through without a signature change.
pub async fn broadcast_prompt(
    filter: BroadcastFilter,
    prompt: String,
    submit: bool,
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<SshClient>,
) -> Result<BroadcastSummary, IpcError> {
    // Snapshot sessions + resolve the controller and the operator while
    // holding the guard, then drop it before any `.await` (never hold the
    // mutex across await).
    let (sessions, controller, operator) = {
        let s = lock(store)?;
        let sessions = s.list_all_sessions().map_err(|e| {
            IpcError::new(codes::E_SQLITE, format!("list sessions for broadcast: {e}"))
        })?;
        // The controller concept is resolved from the store when available.
        // Until a controller is recorded, no session is excluded on that basis.
        let controller = resolve_controller(&s);
        // Likewise the operator: absent a recorded UX-agent session, nothing
        // is excluded on that basis.
        let operator =
            crate::service::operator::operator_ref(&s).map(|r| (r.host_alias, r.tmux_name));
        (sessions, controller, operator)
    };

    let targets = select_targets(&sessions, &filter, controller.as_ref(), operator.as_ref());

    let mut results: Vec<BroadcastResult> = Vec::with_capacity(targets.len());
    let mut sent: u32 = 0;
    let mut failed: u32 = 0;
    for sid in targets {
        // **Re-resolve the row by ID, under the lock, immediately before this
        // target's send** (multi-user M1, the T7 review).
        //
        // The gate and the action had different subjects. `select_targets`
        // judged a row in a SNAPSHOT taken once, while delivery named a
        // `(host_alias, tmux_name)` pair and took one SSH round trip per
        // target — so the longer the fan-out, the longer the window in which
        // the snapshot is no longer true. A tmux name is reusable and
        // `sessions.id` is not: a session killed and re-created under the same
        // name mid-broadcast is a DIFFERENT session, possibly another
        // person's, and the prompt would have landed in it on the authority of
        // a judgement made about the dead one. The same window covers a row
        // claimed, a grant revoked and a session moved between hosts while the
        // fan-out walks.
        //
        // So the row is read again by id and `may_drive` asked again, and the
        // host and name used for the send are the ones that came back with it
        // — never the snapshot's. What remains unrepeated is the SCOPE itself
        // (the grant set, read once per request at the tool layer): that is
        // the same freshness every single-target `send_prompt` has, and this
        // call is "`send_prompt`, fanned out".
        let (host_alias, tmux_name) = match delivery_target(store, &filter.view, sid) {
            Ok(t) => t,
            // Gone, or no longer this caller's to drive. Reported rather than
            // skipped: the caller asked for this session and must not read a
            // short result as "it was delivered".
            Err(e) => {
                failed += 1;
                results.push(BroadcastResult {
                    session_id: sid,
                    ok: false,
                    error: Some(format!("{}: {}", e.code, e.message)),
                });
                continue;
            }
        };
        let res = send_prompt_inner(
            store,
            ssh,
            &host_alias,
            &tmux_name,
            &prompt,
            submit,
            Origin::Unlabeled,
        )
        .await;
        match res {
            Ok(()) => {
                sent += 1;
                results.push(BroadcastResult {
                    session_id: sid,
                    ok: true,
                    error: None,
                });
            }
            Err(e) => {
                failed += 1;
                results.push(BroadcastResult {
                    session_id: sid,
                    ok: false,
                    error: Some(format!("{}: {}", e.code, e.message)),
                });
            }
        }
    }

    Ok(BroadcastSummary {
        sent,
        failed,
        results,
    })
}

/// Best-effort controller lookup. The recorded controller `(host_alias,
/// tmux_name)` lives in the store (Task D); broadcast excludes it so a fan-out
/// never steers the controller session into itself. Degrades to "no controller
/// known" (no exclusion) on any store error.
pub(super) fn resolve_controller(store: &Store) -> Option<(String, String)> {
    store.get_controller().ok().flatten()
}

/// The most scrollback one capture reads. `capture-pane -S -<n>` with an
/// unbounded `n` pulls the whole history of a pane through ssh; nothing in
/// the UI or the control API needs more than this.
pub const MAX_SCROLLBACK_LINES: u32 = 20_000;

pub fn clamp_scrollback(lines: Option<u32>) -> Option<u32> {
    lines.map(|n| n.min(MAX_SCROLLBACK_LINES))
}

/// Capture a session's terminal output. `scrollback_lines = None` returns the
/// visible pane; `Some(n)` includes `n` rows of scrollback history.
pub async fn capture_session_output(
    session_id: i64,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
    scrollback_lines: Option<u32>,
) -> Result<String, IpcError> {
    let (host, name) = crate::service::repo::session_target(store, session_id)?;
    let tmux = exec_for(&host, ssh);
    let text = match clamp_scrollback(scrollback_lines) {
        Some(n) => tmux.capture_pane_scrollback(&name, n).await,
        None => tmux.capture_pane(&name).await,
    }?;
    if !text.trim().is_empty() {
        return Ok(text);
    }
    // The capture answers "" for a pane that is not there and for a host
    // that was never reached (right for the pollers, which keep waiting).
    // Here it would be worded "the pane is empty", a success: Control then
    // concludes the agent printed nothing and waits (review w18-3). Say
    // which it is.
    let lost = lock(store)?
        .get_session_by_id(session_id)?
        .is_none_or(|r| r.lost_at.is_some() || r.status == "ghost");
    if lost {
        return Err(no_pane(&name, &host));
    }
    let probe = format!(
        "tmux has-session -t {} 2>/dev/null",
        crate::shell::quote(&crate::tmux::exact_session(&name))
    );
    match crate::ssh::run_shell_reached(
        ssh.as_ref(),
        &host,
        &probe,
        std::time::Duration::from_secs(10),
    )
    .await
    {
        // Any transport failure: an unreached host is not "the pane is
        // empty" (reviews w18-3, w48-1).
        Err(e) if codes::is_transport_failure(&e.code) => Err(e),
        // tmux's own "no such session" (or no server): exit 1.
        Ok(out) if out.status.code() == Some(1) => Err(no_pane(&name, &host)),
        // There, and blank; or the probe could not tell.
        _ => Ok(text),
    }
}

fn no_pane(name: &str, host: &str) -> IpcError {
    IpcError::new(
        codes::E_NOTFOUND,
        format!("session {name} has no pane on {host}: it ended or was lost, so there is nothing to capture"),
    )
}

/// Default `max_lines` for a pane capture: the tail of the pane returned when
/// the caller chooses no cap.
///
/// In the service layer rather than in `mcp/tools/support.rs`, where it and
/// [`capture_response`] used to live, because the desktop's routed
/// `capture_session` command has a standalone arm: with two copies of the
/// shaping, a watcher's pane on a standalone desktop and the same pane
/// through a hub would be capped differently and noted differently, and
/// nothing would have failed. One implementation, both callers.
pub const CAPTURE_DEFAULT_MAX_LINES: u32 = 200;

/// The text a blank pane answers with. Returning the empty capture verbatim
/// puts an empty block into an MCP caller's conversation and an empty box
/// into the watcher's pane view; neither says "there is nothing on screen".
pub const CAPTURE_EMPTY_PANE: &str = "(session pane is empty — nothing to capture)";

/// Keep only the last `max` lines of `text`. Returns the kept text plus the
/// total line count so the caller can say how much was dropped. `max == 0`
/// means no cap.
pub fn tail_lines(text: &str, max: u32) -> (String, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if max == 0 || total <= max as usize {
        return (text.to_string(), total);
    }
    (lines[total - max as usize..].join("\n"), total)
}

/// Render a pane capture for the caller: the last `max` lines, prefixed with
/// a truncation note when lines were dropped.
pub fn capture_response(text: &str, max: u32) -> String {
    let (kept, total) = tail_lines(text, max);
    if total > kept.lines().count() {
        format!(
            "[capture_session: showing the last {} of {} lines — raise max_lines \
             (0 = no cap) to see more]\n{}",
            kept.lines().count(),
            total,
            kept
        )
    } else {
        kept
    }
}

/// One capture, shaped for whoever asked: [`CAPTURE_EMPTY_PANE`] for a blank
/// pane, otherwise the last `max_lines` (default
/// [`CAPTURE_DEFAULT_MAX_LINES`]) with [`capture_response`]'s note.
///
/// The MCP tool and the desktop command both end here, so the bytes a
/// watcher reads do not depend on which of the two asked.
pub fn shape_capture(text: &str, max_lines: Option<u32>) -> String {
    if text.trim().is_empty() {
        return CAPTURE_EMPTY_PANE.to_string();
    }
    capture_response(text, max_lines.unwrap_or(CAPTURE_DEFAULT_MAX_LINES))
}

#[cfg(test)]
mod prompt_tests {
    use super::*;

    /// A local typing that hangs is cut off, as a may-have-typed error, so
    /// the typing lane it runs in is released (review r3).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_typing_that_hangs_times_out_as_may_have_typed() {
        let t0 = std::time::Instant::now();
        let e = run_local_script("sleep 30", std::time::Duration::from_millis(200))
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_TIMEOUT);
        assert!(codes::may_have_run(&e.code));
        assert!(t0.elapsed() < std::time::Duration::from_secs(10));
        let out = run_local_script("exit 0", TMUX_SCRIPT_TIMEOUT)
            .await
            .unwrap();
        assert!(out.status.success());
    }

    /// Review r5-03-7: `force` does not pass the exited-agent guard, and the
    /// refusal says so and names the ways that do: Restart or the terminal.
    #[tokio::test]
    async fn an_exited_agent_refusal_names_restart_and_the_terminal() {
        use crate::ssh_fake::{FakeSsh, Match, Reply};
        let fake = FakeSsh::new();
        fake.on_host(
            "h",
            Match::contains("tmux"),
            Reply::fail(AGENT_EXITED_STATUS, ""),
        );
        let e = run_tmux_script("h", &fake, "tmux send-keys")
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_INVALID_STATE);
        assert!(agent_exited(&e));
        assert!(!agent_exited(&IpcError::new(codes::E_INVALID_STATE, "x")));
        for want in ["force or not", "Restart", "terminal"] {
            assert!(e.message.contains(want), "{want}: {}", e.message);
        }
    }

    /// ssh exiting 255 before the typing script printed its mark never
    /// reached the host (`SshExec` contract: `Ok`, not `Err`). That is a
    /// transport failure, `E_SSH`, so the composer says "couldn't reach the
    /// host" rather than showing ssh's raw line under `E_TMUX`; and nothing
    /// was typed, so it is not a may-have-run code.
    #[tokio::test]
    async fn a_host_ssh_never_reached_is_a_transport_failure_not_a_tmux_one() {
        use crate::ssh_fake::{FakeSsh, Match, Reply};
        let fake = FakeSsh::new();
        let connect_err = "ssh: connect to host 10.8.0.2 port 22: Connection timed out";
        fake.on_host("h", Match::contains("tmux"), Reply::fail(255, connect_err));
        let e = run_tmux_script("h", &fake, "tmux send-keys")
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_SSH, "{}", e.message);
        assert!(!codes::may_have_run(&e.code));
        assert!(e.message.contains(connect_err), "{}", e.message);
        // A tmux failure on a reached host is still E_TMUX.
        let fake = FakeSsh::new();
        fake.on_host(
            "h",
            Match::contains("tmux"),
            Reply::fail(1, "can't find pane"),
        );
        let e = run_tmux_script("h", &fake, "tmux send-keys")
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_TMUX);
    }

    #[test]
    fn a_bare_enter_is_not_a_prompt() {
        assert!(!is_prompt(""));
        assert!(!is_prompt("  \n"));
        assert!(is_prompt("/clear"));
        assert!(is_prompt("fix it"));
    }

    /// PARITY with the MCP tool's own `keys_refuse_an_unknown_key_and_text_
    /// alongside_it` (`mcp::tools::tests`): validation happens before any
    /// tmux/ssh delivery, so this needs no real backend either.
    #[tokio::test]
    async fn send_prompt_refuses_an_unknown_key_and_text_alongside_it() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let ssh = Arc::new(SshClient::new());
        let bad = send_prompt(
            SendPromptArgs {
                host_alias: "local".into(),
                tmux_name: "dev-keys".into(),
                prompt: String::new(),
                submit: true,
                keys: Some("Delete".into()),
                expect: None,
                client_msg_id: None,
            },
            &store,
            &ssh,
        )
        .await
        .expect_err("unknown key");
        assert_eq!(bad.code, crate::ipc_error::codes::E_VALIDATE);

        let both = send_prompt(
            SendPromptArgs {
                host_alias: "local".into(),
                tmux_name: "dev-keys".into(),
                prompt: "hi".into(),
                submit: true,
                keys: Some("Enter".into()),
                expect: None,
                client_msg_id: None,
            },
            &store,
            &ssh,
        )
        .await
        .expect_err("text and keys");
        assert_eq!(both.code, crate::ipc_error::codes::E_VALIDATE);
    }

    /// The loop guard's stamp goes on ahead of the send and comes off again
    /// when the send fails: a session no tmux can find keeps the
    /// `last_prompt` it had (here one it had none of, and one it had), and
    /// nothing is recorded as sent. Needs no tmux: the failure is the point.
    #[tokio::test]
    async fn a_failed_send_rolls_the_early_last_prompt_stamp_back() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let sid = {
            let s = store.lock().unwrap();
            s.upsert_host("local").unwrap();
            s.upsert_session(
                "fleet-test-no-such-session",
                "local",
                None,
                None,
                1,
                1,
                "running",
                None,
            )
            .unwrap()
        };
        let ssh = Arc::new(SshClient::new());
        let args = || SendPromptArgs {
            host_alias: "local".into(),
            tmux_name: "fleet-test-no-such-session".into(),
            prompt: "Continue ABC-1: fix the login".into(),
            submit: true,
            keys: None,
            expect: None,
            client_msg_id: None,
        };
        send_prompt(args(), &store, &ssh)
            .await
            .expect_err("no such tmux session");
        {
            let s = store.lock().unwrap();
            let row = s.get_session_by_id(sid).unwrap().unwrap();
            assert_eq!(row.last_prompt, None, "rolled back to none: {row:?}");
            s.set_last_prompt(sid, "the one before").unwrap();
        }
        send_prompt(args(), &store, &ssh)
            .await
            .expect_err("no such tmux session");
        let s = store.lock().unwrap();
        let row = s.get_session_by_id(sid).unwrap().unwrap();
        assert_eq!(row.last_prompt.as_deref(), Some("the one before"));
        let hist = s.list_session_events(sid, 10).unwrap();
        assert!(!hist.iter().any(|e| e.kind == "prompt_sent"), "{hist:?}");
    }

    /// PARITY with `keys_press_a_key_without_a_marker_and_without_recording_
    /// a_prompt` (`mcp::tools::tests`) — same real-tmux precedent, driving
    /// `send_prompt` (the standalone/local path `commands::sessions::
    /// routed::send_prompt` calls when there is no hub) directly instead of
    /// through the MCP tool, since that is the code path this fix touches.
    /// Skipped when `tmux` isn't on PATH (the macOS CI runner).
    #[tokio::test]
    async fn send_prompt_local_keys_press_a_key_without_touching_last_prompt() {
        if tokio::process::Command::new("tmux")
            .arg("-V")
            .output()
            .await
            .is_err()
        {
            eprintln!(
                "skipping send_prompt_local_keys_press_a_key_without_touching_last_prompt: no tmux on PATH"
            );
            return;
        }
        let name = format!("fleet-test-send-prompt-keys-{}", std::process::id());
        let created = tokio::process::Command::new("tmux")
            .args(["new-session", "-d", "-s", &name])
            .output()
            .await
            .expect("spawn tmux");
        assert!(created.status.success(), "{created:?}");
        struct KillOnDrop(String);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = std::process::Command::new("tmux")
                    .args(["kill-session", "-t", &self.0])
                    .output();
            }
        }
        let _guard = KillOnDrop(name.clone());

        let store = Mutex::new(Store::open_in_memory().unwrap());
        let sid = {
            let s = store.lock().unwrap();
            s.upsert_host("local").unwrap();
            s.upsert_session(&name, "local", None, None, 1, 1, "running", None)
                .unwrap()
        };
        let ssh = Arc::new(SshClient::new());
        send_prompt(
            SendPromptArgs {
                host_alias: "local".into(),
                tmux_name: name.clone(),
                prompt: String::new(),
                submit: true,
                keys: Some("Escape".into()),
                expect: None,
                client_msg_id: None,
            },
            &store,
            &ssh,
        )
        .await
        .expect("keys");
        let s = store.lock().unwrap();
        let hist = s.list_session_events(sid, 10).unwrap();
        assert!(
            hist.iter()
                .any(|e| e.kind == "keys_sent" && e.detail.as_deref() == Some("Escape")),
            "{hist:?}"
        );
        assert!(!hist.iter().any(|e| e.kind == "prompt_sent"), "{hist:?}");
        let row = s.get_session_by_id(sid).unwrap().unwrap();
        assert!(row.last_prompt.is_none(), "{row:?}");
    }

    /// Only a person's prompt is a touch. Fleet's own words — a peer's wake
    /// nudge, the safe-kill instructions, an inbox delivery — go through
    /// `send_system_prompt` and must not un-archive the session's work or
    /// stamp `last_touch_at` (the tidy planner's one-hour protection):
    /// with auto-tidy on, a chatty peer would otherwise keep a done session
    /// out of tidy indefinitely. Same real-tmux precedent as the keys test
    /// above; skipped when `tmux` isn't on PATH (the macOS CI runner).
    #[tokio::test]
    async fn a_system_prompt_never_touches_a_session_but_a_persons_prompt_does() {
        if tokio::process::Command::new("tmux")
            .arg("-V")
            .output()
            .await
            .is_err()
        {
            eprintln!(
                "skipping a_system_prompt_never_touches_a_session_but_a_persons_prompt_does: no tmux on PATH"
            );
            return;
        }
        let name = format!("fleet-test-send-prompt-touch-{}", std::process::id());
        let created = tokio::process::Command::new("tmux")
            .args(["new-session", "-d", "-s", &name])
            .output()
            .await
            .expect("spawn tmux");
        assert!(created.status.success(), "{created:?}");
        struct KillOnDrop(String);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = std::process::Command::new("tmux")
                    .args(["kill-session", "-t", &self.0])
                    .output();
            }
        }
        let _guard = KillOnDrop(name.clone());

        let store = Mutex::new(Store::open_in_memory().unwrap());
        let sid = {
            let s = store.lock().unwrap();
            s.upsert_host("local").unwrap();
            let sid = s
                .upsert_session(&name, "local", None, None, 1, 1, "running", None)
                .unwrap();
            // A done session, collapsed under its work (M7's UI-only archive).
            s.link_session_work(sid, crate::store::WorkTarget::Key("ABC-1"), "manual")
                .unwrap();
            assert_eq!(s.archive_session_work(sid).unwrap(), 1);
            sid
        };
        let archived = |s: &Store| {
            s.get_session_by_id(sid)
                .unwrap()
                .unwrap()
                .work
                .and_then(|w| w.archived_at)
        };
        let touched = |s: &Store| {
            s.tidy_sessions()
                .unwrap()
                .into_iter()
                .find(|t| t.row.id == sid)
                .expect("the session is a tidy candidate")
                .last_touch_at
        };
        let ssh = Arc::new(SshClient::new());

        // The peer wake path (`peer::apply::apply_inbound`) hands its nudge
        // to `send_system_prompt`, as do safe-kill and inbox delivery.
        send_system_prompt(
            "local",
            &name,
            "[fleet] message #7 from another fleet is in your inbox",
            true,
            &store,
            &ssh,
        )
        .await
        .expect("wake nudge");
        {
            let s = store.lock().unwrap();
            assert!(archived(&s).is_some(), "a wake nudge must not un-archive");
            assert_eq!(touched(&s), None, "a wake nudge is not a touch");
            // It was still delivered and recorded, just not as a person's use.
            let hist = s.list_session_events(sid, 10).unwrap();
            assert!(hist.iter().any(|e| e.kind == "prompt_sent"), "{hist:?}");
        }

        send_prompt(
            SendPromptArgs {
                host_alias: "local".into(),
                tmux_name: name.clone(),
                prompt: "fix the failing test".into(),
                submit: true,
                keys: None,
                expect: None,
                client_msg_id: None,
            },
            &store,
            &ssh,
        )
        .await
        .expect("a person's prompt");
        let s = store.lock().unwrap();
        assert_eq!(archived(&s), None, "a person's prompt un-archives");
        assert!(touched(&s).is_some(), "a person's prompt is a touch");
    }
}
