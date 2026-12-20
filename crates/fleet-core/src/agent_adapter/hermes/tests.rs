//! The Hermes adapter against hermes-agent 1.0.8's screens (`V1_*`, captured
//! from a running one) and 0.19.0's, laid out from its render code
//! (`cli.py`): see the module docs. Box widths and spacing follow `_append_panel_line`
//! (`│ ` + text padded to the box + ` │`) and `_build_status_bar_text`.

use super::*;
use crate::agent_adapter::{by_id, for_session};

fn hermes() -> &'static dyn AgentAdapter {
    by_id("hermes").expect("hermes has an adapter")
}

const ID: &str = "20261103_152210_a1b2c3";

/// A 1.0 id, as `hermes --resume` takes it.
const V1_ID: &str = "local-078b7113ee4fb47017779c51d8e20611d81570534ba319b961e6db9675f7851f";

/// The REPL between turns: the last reply above, then the status bar, the
/// rules and an empty input line.
const IDLE: &str = "\
╭─ ⚕ Hermes ───────────────────────────────────────────────────────────╮
│ Done: the tests pass.                                                │
╰──────────────────────────────────────────────────────────────────────╯

⚕ claude-sonnet-5 │ 12.4K/200K │ 6% │ 3m │ idle 12s │ ⚠ YOLO
────────────────────────────────────────────────────────────────────────
❯ 
────────────────────────────────────────────────────────────────────────
";

/// Mid-turn: the spinner line above the spacer, `⚕ ❯` on the input line.
const WORKING: &str = "\
  ┊ 💻 terminal  cargo test  2.1s

  💻 terminal  ( 12.3s)

⚕ claude-sonnet-5 │ 13.0K/200K │ 7% │ 3m │ 12s │ ⚠ YOLO
────────────────────────────────────────────────────────────────────────
⚕ ❯ 
────────────────────────────────────────────────────────────────────────
";

/// A dangerous-command approval (without `--yolo`, or after `/yolo off`).
const APPROVAL: &str = "\
╭────────────────────────────────────────────────────────────╮
│ ⚠️  Dangerous Command                                       │
│                                                            │
│ rm -rf build/                                              │
│                                                            │
│ ❯ 1. Allow once                                            │
│   2. Allow for this session                                │
│   3. Add to permanent allowlist                            │
│   4. Deny                                                  │
│                                                            │
│ Recursive delete of a directory                            │
╰────────────────────────────────────────────────────────────╯

⚕ claude-sonnet-5 │ 13.2K/200K │ 7% │ 4m │ ⚠ YOLO
────────────────────────────────────────────────────────────────────────
⚠ ❯ 
────────────────────────────────────────────────────────────────────────
";

/// The clarify tool's question panel.
const QUESTION: &str = "\
╭─ Hermes needs your input ──────────────────────────────────╮
│                                                            │
│ Which database should the service use?                     │
│                                                            │
│ ❯ 1. Postgres                                              │
│   2. SQLite                                                │
│   3. Other (type your answer)                              │
│                                                            │
╰────────────────────────────────────────────────────────────╯

⚕ claude-sonnet-5 │ 13.4K/200K │ 7% │ 4m
────────────────────────────────────────────────────────────────────────
? ❯ 
────────────────────────────────────────────────────────────────────────
";

/// The first-run guard when no provider is configured.
const FIRST_RUN: &str = "
It looks like Hermes isn't configured yet -- no API keys or providers found.

  Run:  hermes setup

Run setup now? [Y/n] ";

/// Hermes exited; the fallback shell's prompt (a `❯` theme) took over.
const EXITED: &str = "\
────────────────────────────────────────────────────────────────────────
❯ /quit
────────────────────────────────────────────────────────────────────────
Resume this session with: hermes --resume 20261103_152210_a1b2c3

~/repo on main
❯ 
";

#[test]
fn a_hermes_row_gets_the_hermes_adapter() {
    assert_eq!(hermes().label(), "Hermes");
    assert_eq!(hermes().id(), crate::store::AGENT_HERMES);
    assert!(crate::store::AGENTS.contains(&hermes().id()));
    assert_eq!(
        for_session("work", Some("hermes")).map(|a| a.id()),
        Some("hermes")
    );
    assert!(for_session("shell", Some("hermes")).is_none());
}

#[test]
fn hermes_resumes_by_id_falls_back_fresh_and_starts_bare() {
    let a = hermes();
    let launch = ClaudeLaunch {
        model: Some("anthropic/claude-sonnet-5".into()),
        effort: Some("high".into()),
        profile: Some("ignored".into()),
    };
    let path = crate::tmux::VOICE_PATH_PREFIX;
    let base = "hermes chat --cli --yolo";
    let m = " -m 'anthropic/claude-sonnet-5'";
    assert_eq!(
        a.launch_command(Some(ID), "dev-x", &launch),
        format!("{path}{base} --resume '{ID}'{m} 2>/dev/null || {base}{m}; exec ${{SHELL:-/bin/zsh}} -l")
    );
    assert_eq!(
        a.start_command("dev-x", &launch),
        format!("{path}{base}{m}; exec ${{SHELL:-/bin/zsh}} -l")
    );
    // No effort flag (Hermes has none) and no profile.
    let cont = a.launch_command(None, "dev-x", &launch);
    assert!(
        !cont.contains("high") && !cont.contains("ignored"),
        "{cont}"
    );
    // Without an id: the cwd's newest CLI session from state.db, never
    // Hermes' own `-c` (newest anywhere, and it changes directory).
    assert!(cont.contains("id=$(python3 -c '"), "{cont}");
    assert!(cont.contains("state.db"), "{cont}");
    assert!(
        cont.contains(&format!(
            "then {base} --resume \"$id\"{m} || {base}{m}; else {base}{m}; fi"
        )),
        "{cont}"
    );
    assert!(
        !cont.contains("--yolo -c") && !cont.contains("--continue"),
        "{cont}"
    );
    assert!(!cont.contains('\n'), "one line: {cont}");
    assert_eq!(
        a.start_command("dev-x", &ClaudeLaunch::default()),
        format!("{path}{base}; exec ${{SHELL:-/bin/zsh}} -l")
    );
}

/// What the relaunch lookup finds from `cwd` in a `state.db` made by `sql`,
/// run by a shell as the pane runs it.
fn newest(sql: &str, cwd: &std::path::Path) -> String {
    // Hermes records the cwd as Python sees it, links resolved: macOS's temp
    // dir is under `/var`, a link to `/private/var`. Windows keeps the path
    // as given, as canonicalizing there adds a `\\?\` prefix.
    let recorded = if cfg!(windows) {
        cwd.to_path_buf()
    } else {
        cwd.canonicalize().unwrap()
    };
    let home = tempfile::tempdir().unwrap();
    let db = rusqlite::Connection::open(home.path().join("state.db")).unwrap();
    db.execute_batch(&sql.replace("CWD", recorded.to_str().unwrap()))
        .unwrap();
    drop(db);
    let out = std::process::Command::new("sh")
        .args(["-c", &format!("{}; printf %s \"$id\"", newest_in_cwd())])
        .current_dir(cwd)
        .env("HERMES_HOME", home.path())
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// The columns of 0.19's `sessions` the lookup reads.
const V0_19_TABLE: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL,
    cwd TEXT, started_at REAL NOT NULL, message_count INTEGER DEFAULT 0);";

/// The same for 1.0.8, with its queue of prompts not yet in a transcript.
const V1_TABLES: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL,
    cwd TEXT, started_at REAL NOT NULL, message_count INTEGER DEFAULT 0, created_source TEXT);
    CREATE TABLE session_admissions (target_session_id TEXT);";

#[test]
fn a_relaunch_finds_the_cwds_newest_0_19_session() {
    let dir = tempfile::tempdir().unwrap();
    let rows = "INSERT INTO sessions VALUES
        ('older', 'cli', 'CWD', 1, 4),
        ('newest', 'cli', 'CWD', 2, 4),
        ('telegram', 'telegram', 'CWD', 3, 4),
        ('elsewhere', 'cli', '/elsewhere', 4, 4);";
    assert_eq!(
        newest(&format!("{V0_19_TABLE}{rows}"), dir.path()),
        "newest"
    );
    assert_eq!(newest(V0_19_TABLE, dir.path()), "", "none: start fresh");
}

#[test]
fn a_relaunch_finds_the_cwds_newest_interactive_1_0_session() {
    let dir = tempfile::tempdir().unwrap();
    let find = |rows: &str| {
        let sql = format!("{V1_TABLES}INSERT INTO sessions VALUES {rows};");
        newest(&sql, dir.path())
    };
    // One 0.19 left behind, then one 1.0 relabelled, then everything a
    // relaunch must not land in.
    let old = "('old', 'cli', 'CWD', 1, 4, NULL)";
    let relabelled = "('relabelled', 'local', 'CWD', 2, 4, 'cli')";
    let others = "('oneshot', 'oneshot', 'CWD', 3, 4, 'oneshot'),
        ('tool', 'tool', 'CWD', 4, 4, 'tool'),
        ('desktop', 'local', 'CWD', 5, 4, 'desktop'),
        ('editor', 'local', 'CWD', 6, 4, 'acp'),
        ('subagent', 'cli', 'CWD', 7, 4, 'subagent'),
        ('unlabelled', 'local', 'CWD', 8, 4, NULL),
        ('empty', 'cli', 'CWD', 9, 0, 'cli'),
        ('elsewhere', 'local', '/elsewhere', 10, 4, 'cli')";
    assert_eq!(find(&format!("{old},{relabelled},{others}")), "relabelled");
    assert_eq!(find(&format!("{old},{others}")), "old");
    assert_eq!(find(others), "", "none: start fresh");
    // Not relabelled yet.
    assert_eq!(
        find(&format!(
            "{relabelled},('created', 'cli', 'CWD', 3, 1, 'cli')"
        )),
        "created"
    );
    // Its first prompt was admitted, but is not in the transcript yet.
    assert_eq!(
        find(&format!(
            "{old},('admitted', 'cli', 'CWD', 2, 0, 'cli');
             INSERT INTO session_admissions VALUES ('admitted')"
        )),
        "admitted"
    );
}

#[test]
fn hermes_ids_are_its_own_two_shapes() {
    let a = hermes();
    assert!(a.valid_conversation_id(ID));
    assert!(a.valid_conversation_id(V1_ID));
    assert!(a
        .launch_command(Some(V1_ID), "dev-x", &ClaudeLaunch::default())
        .contains(&format!(" --resume '{V1_ID}' ")));
    let digest = V1_ID.strip_prefix("local-").unwrap();
    for bad in [
        digest.to_string(),
        "local-".into(),
        "078b7113".into(),
        // The exit summary's short form.
        V1_ID[..22].into(),
        V1_ID[..69].into(),
        format!("{V1_ID}0"),
        format!("{V1_ID}\n"),
        format!(" {V1_ID}"),
        format!("local-{}", digest.to_uppercase()),
        format!("LOCAL-{digest}"),
        format!("local_{digest}"),
        format!("local-{}", "g".repeat(64)),
        format!("local-{}", "\u{e9}".repeat(32)),
        format!("local-{:<64}", "'; rm -rf ~ #"),
    ] {
        assert!(!a.valid_conversation_id(&bad), "{bad:?}");
    }
    for bad in [
        "",
        "20261103_152210_a1b2c",
        "20261103_152210_A1B2C3",
        "20261103-152210_a1b2c3",
        "x'; rm -rf ~ #_a1b2c3xx",
        "0b6f1f9e-3c2a-4b1e-9a8d-1c2b3d4e5f60",
    ] {
        assert!(!a.valid_conversation_id(bad), "{bad}");
    }
    assert_eq!(a.mint_conversation_id(), None);
}

#[test]
fn hermes_model_switch_is_kept_for_a_relaunch() {
    let a = hermes();
    assert_eq!(
        a.launch_switch("/model anthropic/claude-opus-4.8"),
        Some(LaunchSwitch::Model(Some("anthropic/claude-opus-4.8")))
    );
    assert_eq!(a.launch_switch("/model"), None, "the picker");
    assert_eq!(a.launch_switch("/model x --global"), None);
    assert_eq!(a.launch_switch("/reasoning high"), None);
    assert_eq!(a.launch_switch("fix the bug"), None);
    assert!(a.effort_levels().is_empty());
    assert!(a.slash_commands().iter().any(|c| c.name == "model"));
}

#[test]
fn an_idle_repl_reads_idle_with_its_context() {
    let intel = hermes().analyze_pane(IDLE);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Idle));
    assert_eq!(intel.context_pct, Some(6.0));
    assert_eq!(intel.stuck, None);
    assert!(intel.pending_input.is_none());
    assert_eq!(hermes().spinner_line(IDLE), None);
}

#[test]
fn a_working_repl_reads_working_with_its_spinner() {
    let intel = hermes().analyze_pane(WORKING);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Working));
    assert_eq!(intel.activity.as_deref(), Some("💻 terminal  ( 12.3s)"));
    assert_eq!(intel.context_pct, Some(7.0));
    assert_eq!(
        hermes().spinner_line(WORKING).as_deref(),
        Some("💻 terminal  ( 12.3s)")
    );
}

#[test]
fn an_approval_panel_becomes_a_permission_card() {
    let intel = hermes().analyze_pane(APPROVAL);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Blocked));
    assert_eq!(intel.waiting_for, Some(WaitingFor::Permission));
    let p = intel.pending_input.expect("a card");
    assert_eq!(p.kind, "permission");
    assert_eq!(
        p.question.as_deref(),
        Some("Recursive delete of a directory")
    );
    assert_eq!(p.detail.as_deref(), Some("rm -rf build/"));
    let labels: Vec<_> = p
        .options
        .iter()
        .map(|o| (o.n, o.label.as_str(), o.selected))
        .collect();
    assert_eq!(
        labels,
        [
            (1, "Allow once", true),
            (2, "Allow for this session", false),
            (3, "Add to permanent allowlist", false),
            (4, "Deny", false),
        ]
    );
    assert_eq!(
        intel.activity.as_deref(),
        Some("waiting for permission: Recursive delete of a directory")
    );
}

#[test]
fn a_question_panel_becomes_an_input_card() {
    let intel = hermes().analyze_pane(QUESTION);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Blocked));
    assert_eq!(intel.waiting_for, Some(WaitingFor::Input));
    let p = intel.pending_input.expect("a card");
    assert_eq!(
        p.question.as_deref(),
        Some("Which database should the service use?")
    );
    let labels: Vec<_> = p.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["Postgres", "SQLite", "Other (type your answer)"]);
    assert!(p.options[0].selected);
}

#[test]
fn a_panel_left_in_scrollback_is_not_a_card() {
    // The approval was answered: the panel scrolled up, the turn went on.
    let pane = format!("{APPROVAL}\n{WORKING}");
    let intel = hermes().analyze_pane(&pane);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Working));
    assert!(intel.pending_input.is_none());
}

#[test]
fn the_first_run_guard_is_a_sign_in_stuck_state() {
    let intel = hermes().analyze_pane(FIRST_RUN);
    assert_eq!(intel.stuck, Some(StuckKind::AuthMenu));
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Blocked));
}

#[test]
fn a_shell_prompt_after_hermes_exits_is_not_read_as_hermes() {
    let intel = hermes().analyze_pane(EXITED);
    assert_eq!(intel.derived_status, None);
    assert!(intel.pending_input.is_none());
}

#[test]
fn a_profile_prompt_reads_idle_and_a_password_blocked() {
    let profile = IDLE.replace("\n❯ \n", "\ncoder ❯ \n");
    assert_eq!(
        hermes().analyze_pane(&profile).derived_status,
        Some(ClaudeStatus::Idle)
    );
    let password = IDLE.replace("\n❯ \n", "\n🔐 ❯ \n");
    let intel = hermes().analyze_pane(&password);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Blocked));
    assert_eq!(intel.activity.as_deref(), Some("waiting for a password"));
}

#[test]
fn hermes_has_no_transcript_reader_yet() {
    assert!(hermes().parse_transcript("{}").is_empty());
}

// ---- hermes-agent 1.0.8, captured with `tmux capture-pane -p` at 100 columns.

/// A fresh session: plain rules, a rotating hint in the empty input line.
const V1_FRESH: &str = "\
Welcome to Hermes Agent! Type your message or /help for commands.
✦ Tip: /rollback diff 2 previews what changed since checkpoint 2 without restoring anything.

────────────────────────────────────────────────────────────────────────────────────────────────────
❯ What changed in this repo recently?
────────────────────────────────────────────────────────────────────────────────────────────────────
 ☤ Swift-Qwen4-35B-A3B NVFP4 · ctx -- · [░░░░░░░░░░] -- · 1s · ⏲ 0s  / commands · @ files · ! shell
";

/// After a turn: its footer, then the session's title in the top rule.
const V1_IDLE: &str = "\
────────────────────────────────────────
❯ Run exactly this command in the terminal tool: sleep 12 && echo done
────────────────────────────────────────

done
────────────────────────────────────────

─ 15.2s · ran 1 command · 5:18 PM
─────────────────────────────────────────────────── Run exactly this command in the terminal tool… ─
❯ What changed in this repo recently?
────────────────────────────────────────────────────────────────────────────────────────────────────
 ☤ Swift-Qwen4-35B-A3B NVFP4 · ~12.6K/65.5K pinned · [██░░░░░░░░] ~19% · ◎ 50.0% · ◷ 1.0s · ↑ 39...
";

/// Mid-turn: the running tool is in the top rule.
const V1_WORKING: &str = "\
❯ Run exactly this command in the terminal tool: sleep 12 && echo done
────────────────────────────────────────

────────────────────────────────────────
The user is asking me to execute a specific command in the terminal tool.
∴ Thought for 0s
────────────────────────────────────────
── ⠏ 💻 sleep 12 + 1 command · 3s · ↓ 48 tok ────── Run exactly this command in the terminal tool… ─
☤ ❯ type to redirect this turn · Tab queues it for after
────────────────────────────────────────────────────────────────────────────────────────────────────
 ☤ Swift-Qwen4-35B-A3B NVFP4 · 12.4K/65.5K pinned · [██░░░░░░░░] 19% · ◷ 1.6s · ↑ 29 t/s · 8s · ⏱ 2s
";

const V1_APPROVAL: &str = "\
I'll go ahead and run it.
∴ Thought for 1s
────────────────────────────────────────
╭─────────────────────────────────────────────────────╮
│ ⚠️   Dangerous Command                                │
│                                                     │
│ git reset --hard                                    │
│                                                     │
│ ❯ 1. Allow once                                     │
│   2. Allow for this session                         │
│   3. Add to permanent allowlist                     │
│   4. Deny                                           │
│                                                     │
│ git reset --hard (destroys uncommitted changes)     │
╰─────────────────────────────────────────────────────╯

  ↑/↓ to select, Enter to confirm  (298s)
── ⠴ 💻 git reset --hard · 4s · ↓ 342 tok ────────────────────── Run sleep 12 && echo done command ─
⚠ ❯
────────────────────────────────────────────────────────────────────────────────────────────────────
 ☤ Swift-Qwen4-35B-A3B NVFP4 · 13.4K/65.5K pinned · [██░░░░░░░░] 20% · ◎ 85.9% · ◷ 1.1s · ↑ 140 t...
";

const V1_QUESTION: &str = "\
∴ Thought for 0s
────────────────────────────────────────
╭─ Hermes Agent needs your input ────────────────╮
│ 1 question                                     │
│ ▸ Which database should we use?                │
│   ❯ 1. Postgres (Recommended)                  │
│     2. SQLite                                  │
│     3. Other (type your answer)                │
╰────────────────────────────────────────────────╯

  ↑/↓ to select, Enter to lock, Tab next question  (88s)
── ⠴ ❓ Which database should we use? · 2s · ↓ 79 tok ────────── Run sleep 12 && echo done command ─
? ❯
────────────────────────────────────────────────────────────────────────────────────────────────────
 ☤ Swift-Qwen4-35B-A3B NVFP4 · 12.6K/65.5K pinned · [██░░░░░░░░] 19% · ◎ 66.7% · ◷ 0.9s · ↑ 59 t/...
";

/// The password prompt: the input line is masked and has no `❯`, and the
/// message above is echoed with one.
const V1_PASSWORD: &str = "\
────────────────────────────────────────
❯ Run exactly this command in the terminal tool: sudo -k true
────────────────────────────────────────
╭─ 🔐 Sudo Password Required ───────────────────────────────╮
│                                                           │
│ Enter password below (hidden), or press Enter to skip     │
│                                                           │
╰───────────────────────────────────────────────────────────╯

  password hidden · Enter to skip  (43s)
── ⠦ 💻 sudo -k true · 3s · ↓ 244 tok ────────────────────────── Run sleep 12 && echo done command ─
****type password (hidden), Enter to submit · ESC to skip
────────────────────────────────────────────────────────────────────────────────────────────────────
 ☤ Swift-Qwen4-35B-A3B NVFP4 · 15.2K/65.5K pinned · [██░░░░░░░░] 23% · ◎ 91.2% · ◷ 1.4s · ↑ 173 t...
";

/// A two-line draft.
const V1_DRAFT: &str = "\
─ 5.3s · 5:20 PM
──────────────────────────────────────────────────────────────── Run sleep 12 && echo done command ─
❯ first line
second line
────────────────────────────────────────────────────────────────────────────────────────────────────
 ☤ Swift-Qwen4-35B-A3B NVFP4 · ~15.8K/65.5K pinned · [██░░░░░░░░] ~24% · ◎ 92.0% · ◷ 1.5s · ↑ 174...
";

/// The completions menu, between the composer and the status line.
const V1_MENU: &str = "\
─ 5.3s · 5:20 PM
──────────────────────────────────────────────────────────────── Run sleep 12 && echo done command ─
❯ /moa
────────────────────────────────────────────────────────────────────────────────────────────────────
 /moa    Run one prompt through the default Mixture of Agents preset, then restore your model (...
 /model  Switch model (session-scoped; --global to persist) (usage: /model [model|reset] [--pro...
 ☤ Swift-Qwen4-35B-A3B NVFP4 · ~15.8K/65.5K pinned · [██░░░░░░░░] ~24% · ◎ 92.0% · ◷ 1.5s · ↑ 174...
";

/// Hermes 1.0 exited to bash (the message echo is laid out from V1_IDLE's).
const V1_EXITED: &str = "\
────────────────────────────────────────
❯ Say hi.
────────────────────────────────────────

Resume this session with:
  hermes --resume local-713600f18c257267671896b0aec191a648585e8c9faa9cfabf209a248045c52d
  hermes -c \"Say hi.\"
Session:        local-713600f18c257267671896b0aec191a648585e8c9faa9cfabf209a248045c52d
Title:          Say hi.
Duration:       17s
Messages:       2 (1 user, 0 tool calls)
bash-5.2$
";

#[test]
fn a_1_0_repl_between_turns_reads_idle_with_its_context() {
    let fresh = hermes().analyze_pane(V1_FRESH);
    assert_eq!(fresh.derived_status, Some(ClaudeStatus::Idle));
    assert_eq!(fresh.context_pct, None, "not counted yet");
    for (pane, pct) in [(V1_IDLE, 19.0), (V1_DRAFT, 24.0), (V1_MENU, 24.0)] {
        let intel = hermes().analyze_pane(pane);
        assert_eq!(intel.derived_status, Some(ClaudeStatus::Idle), "{pane}");
        assert_eq!(intel.context_pct, Some(pct), "{pane}");
        assert_eq!(intel.activity, None, "{pane}");
        assert!(intel.pending_input.is_none(), "{pane}");
        assert_eq!(hermes().spinner_line(pane), None, "{pane}");
    }
}

#[test]
fn a_1_0_turn_reads_working_with_the_tool_in_its_rule() {
    let intel = hermes().analyze_pane(V1_WORKING);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Working));
    assert_eq!(intel.context_pct, Some(19.0));
    let tool = "💻 sleep 12 + 1 command · 3s · ↓ 48 tok";
    assert_eq!(intel.activity.as_deref(), Some(tool));
    assert_eq!(hermes().spinner_line(V1_WORKING).as_deref(), Some(tool));
}

#[test]
fn a_1_0_approval_becomes_a_permission_card() {
    let intel = hermes().analyze_pane(V1_APPROVAL);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Blocked));
    assert_eq!(intel.waiting_for, Some(WaitingFor::Permission));
    assert_eq!(intel.context_pct, Some(20.0));
    let p = intel.pending_input.expect("a card");
    assert_eq!(p.detail.as_deref(), Some("git reset --hard"));
    assert_eq!(
        p.question.as_deref(),
        Some("git reset --hard (destroys uncommitted changes)")
    );
    let labels: Vec<_> = p.options.iter().map(|o| (o.n, o.selected)).collect();
    assert_eq!(labels, [(1, true), (2, false), (3, false), (4, false)]);
}

#[test]
fn a_1_0_question_becomes_an_input_card() {
    let intel = hermes().analyze_pane(V1_QUESTION);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Blocked));
    assert_eq!(intel.waiting_for, Some(WaitingFor::Input));
    let p = intel.pending_input.expect("a card");
    assert_eq!(
        p.question.as_deref(),
        Some("Which database should we use?"),
        "without the panel's count and marker"
    );
    let labels: Vec<_> = p.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Postgres (Recommended)",
            "SQLite",
            "Other (type your answer)"
        ]
    );
}

#[test]
fn a_1_0_password_prompt_is_blocked_not_the_echoed_message() {
    let intel = hermes().analyze_pane(V1_PASSWORD);
    assert_eq!(intel.derived_status, Some(ClaudeStatus::Blocked));
    assert_eq!(intel.activity.as_deref(), Some("waiting for a password"));
    assert!(intel.pending_input.is_none());
}

#[test]
fn a_1_0_message_echo_is_not_an_input_line_once_hermes_exits() {
    let intel = hermes().analyze_pane(V1_EXITED);
    assert_eq!(intel.derived_status, None);
}

#[test]
fn the_1_0_classic_layout_reads_like_0_19() {
    for (pane, status) in [
        (IDLE, ClaudeStatus::Idle),
        (WORKING, ClaudeStatus::Working),
        (APPROVAL, ClaudeStatus::Blocked),
    ] {
        let intel = hermes().analyze_pane(&pane.replace('⚕', "☤"));
        assert_eq!(intel.derived_status, Some(status), "{pane}");
        assert!(intel.context_pct.is_some(), "{pane}");
    }
}

#[test]
fn a_context_gauge_is_read_past_its_bar() {
    assert_eq!(
        context_pct("⚕ m │ 36.6K/65.5K │ [█░] 56% │ 54s"),
        Some(56.0)
    );
    assert_eq!(context_pct("☤ m · [█░] ~41% · ◎ 40.0%"), Some(41.0));
    assert_eq!(context_pct("☤ m · [░░] -- · ◎ 50.0%"), None);
}
