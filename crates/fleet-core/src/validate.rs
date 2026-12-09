//! Input validation for values that flow from the frontend (or the DB) into
//! shell commands, SSH invocations, and filesystem paths.
//!
//! The command layer must not trust the frontend: DevTools and direct IPC
//! calls bypass any UI-side checks. Every alias / name / path component is
//! validated here before it reaches `ssh`, `git`, `tmux`, or a path string.

use crate::ipc_error::{codes, IpcError};

// ---------------------------------------------------------------------------
// Shared sub-checks. Each public validator below is a composition of these;
// the `label` is the noun the error message names ("host alias", "branch",
// "file path", …) so every call site keeps its exact wording.
// ---------------------------------------------------------------------------

fn invalid(message: impl Into<String>) -> IpcError {
    IpcError::new(codes::E_INVALID, message)
}

/// `{label} must not be empty` — byte-empty, not trimmed (see [`not_blank`]
/// for the whitespace-only variant).
fn non_empty(label: &str, value: &str) -> Result<(), IpcError> {
    if value.is_empty() {
        return Err(invalid(format!("{label} must not be empty")));
    }
    Ok(())
}

/// `{label} must not start with '-'` — a leading `-` would be parsed as an
/// option by `ssh`, `git`, `tmux -t`, `claude`, …
fn no_leading_dash(label: &str, value: &str) -> Result<(), IpcError> {
    if value.starts_with('-') {
        return Err(invalid(format!("{label} must not start with '-'")));
    }
    Ok(())
}

/// `{label} must not contain control characters`.
fn no_control(label: &str, value: &str) -> Result<(), IpcError> {
    if value.chars().any(|c| c.is_control()) {
        return Err(invalid(format!(
            "{label} must not contain control characters"
        )));
    }
    Ok(())
}

/// `{label} must not contain a '..' component` — `..` as a whole path
/// component on any of `seps` (`a/../b`, `../x`, `x/..` all escape the
/// intended tree). A `..` that is merely a substring of a name is fine.
fn no_dotdot_component(label: &str, value: &str, seps: &[char]) -> Result<(), IpcError> {
    if value.split(seps).any(|component| component == "..") {
        return Err(invalid(format!(
            "{label} must not contain a '..' component"
        )));
    }
    Ok(())
}

/// Byte-length cap with a caller-supplied message (the three call sites each
/// have their own historical wording).
fn max_len(value: &str, max: usize, message: &str) -> Result<(), IpcError> {
    if value.len() > max {
        return Err(invalid(message));
    }
    Ok(())
}

/// Lowercase hexadecimal digit — what git object names and canonical UUIDs
/// are made of.
fn is_lower_hex(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, 'a'..='f')
}

/// Validate an SSH host alias (or `~/.ssh/config` alias).
///
/// `ssh` treats an argument that begins with `-` as an option, so an alias
/// like `-oProxyCommand=<cmd>` would be parsed as an SSH option and achieve
/// arbitrary local command execution. We reject a leading `-`, whitespace,
/// control characters, and anything outside `[A-Za-z0-9._-]`, and cap the
/// length. (`run`/`run_cancellable` additionally pass `--` before the host
/// as belt-and-suspenders.)
///
/// On a hub with `hub.local_host=false` the alias `local` is then refused
/// with `E_NOTFOUND` (see `service::hub::ensure_local_allowed`): every entry
/// point that names a target host validates it here. For a value that is
/// only an ssh alias or a settings key, never a fleet target, use
/// [`host_alias_syntax`].
pub fn host_alias(alias: &str) -> Result<(), IpcError> {
    host_alias_syntax(alias)?;
    crate::service::hub::ensure_local_allowed(alias)
}

/// The character checks of [`host_alias`] alone, without the `local` guard:
/// for an `~/.ssh/config` alias handed to `ssh`, or a host key in a settings
/// map, neither of which runs anything on the `local` host.
pub fn host_alias_syntax(alias: &str) -> Result<(), IpcError> {
    non_empty("host alias", alias)?;
    max_len(alias, 255, "host alias is too long")?;
    no_leading_dash("host alias", alias)?;
    if !alias
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(invalid(
            "host alias may contain only letters, digits, '.', '_' and '-'",
        ));
    }
    Ok(())
}

/// Validate a single filesystem path component — a project owner, repo name,
/// or worktree directory name. Rejects empty, `.`/`..`, path separators, a
/// leading `-`, and control characters, so a crafted value cannot traverse
/// out of the intended directory or be mistaken for a command option.
pub fn path_component(label: &str, value: &str) -> Result<(), IpcError> {
    non_empty(label, value)?;
    if value == "." || value == ".." {
        return Err(invalid(format!("{label} must not be '.' or '..'")));
    }
    if value.contains('/') || value.contains('\\') {
        return Err(invalid(format!(
            "{label} must not contain a path separator"
        )));
    }
    no_leading_dash(label, value)?;
    no_control(label, value)
}

/// Validate a git ref (branch) name. Branches legitimately contain `/`
/// (`feature/x`), so that is allowed — but a leading `-` would be read as a
/// `git` option, and whitespace / control characters / `..` are rejected.
pub fn git_ref(value: &str) -> Result<(), IpcError> {
    non_empty("branch", value)?;
    no_leading_dash("branch", value)?;
    if value.contains("..") {
        return Err(invalid("branch must not contain '..'"));
    }
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid(
            "branch must not contain whitespace or control characters",
        ));
    }
    Ok(())
}

/// Validate the name of a branch fleet is about to CREATE (a new worktree's,
/// a fork's): [`git_ref`] plus git's own `check-ref-format --branch` rules,
/// the same list as the dialogs' `validateBranchName`
/// (`src/lib/branch-slug.ts`). [`git_ref`] alone is looser than git, so a
/// name like `x.lock` or `a:b` would reach `git worktree add` and come back
/// as raw stderr instead of a clear refusal.
pub fn branch_name(value: &str) -> Result<(), IpcError> {
    git_ref(value)?;
    if value
        .chars()
        .any(|c| matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
    {
        return Err(invalid("branch must not contain ~ ^ : ? * [ or \\"));
    }
    if value.starts_with('/') || value.ends_with('/') {
        return Err(invalid("branch must not start or end with '/'"));
    }
    if value.ends_with('.') || value.ends_with(".lock") {
        return Err(invalid("branch must not end with '.' or '.lock'"));
    }
    // git refuses `.lock` at the end of ANY component, not only the last.
    if value.split('/').any(|seg| seg.ends_with(".lock")) {
        return Err(invalid("a branch name component must not end with '.lock'"));
    }
    if value.contains("//") || value.contains("@{") {
        return Err(invalid("branch must not contain '//' or '@{'"));
    }
    if value.split('/').any(|seg| seg.starts_with('.')) {
        return Err(invalid("a branch name component must not start with '.'"));
    }
    if value == "@" {
        return Err(invalid("'@' is not a valid branch name"));
    }
    Ok(())
}

/// Validate a git commit hash supplied by the frontend (the commit the user
/// clicked in the History graph). Git object names are lowercase hex; we
/// accept an abbreviated or full SHA-1 (4–40 chars) and nothing else, so the
/// value cannot be read as an option or inject shell/git syntax.
pub fn commit_hash(value: &str) -> Result<(), IpcError> {
    if value.len() < 4 || value.len() > 40 {
        return Err(invalid("commit hash must be 4–40 characters"));
    }
    if !value.chars().all(is_lower_hex) {
        return Err(invalid("commit hash must be lowercase hexadecimal"));
    }
    Ok(())
}

/// Validate a Claude Code `tool_use` block id (`toolu_…`): 1–100 chars of
/// `[A-Za-z0-9_-]`. It is grepped for in a transcript on the host, so
/// nothing that could be read as shell or a grep option gets through.
pub fn tool_use_id(value: &str) -> Result<(), IpcError> {
    let ok = !value.is_empty()
        && value.len() <= 100
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(invalid(
            "tool use id must be 1–100 characters of [A-Za-z0-9_-]",
        ))
    }
}

/// Validate a Claude Code session id (a canonical lowercase UUID,
/// `8-4-4-4-12` hex). The app generates these as UUIDv4 and interpolates them
/// into the pane launch command, so this guards a tampered DB value from
/// injecting shell. Anything not matching the exact shape is rejected.
pub fn claude_session_id(value: &str) -> Result<(), IpcError> {
    let groups = [8usize, 4, 4, 4, 12];
    let parts: Vec<&str> = value.split('-').collect();
    let shape_ok = parts.len() == groups.len()
        && parts
            .iter()
            .zip(groups)
            .all(|(p, n)| p.len() == n && p.chars().all(is_lower_hex));
    if shape_ok {
        Ok(())
    } else {
        Err(invalid("claude session id must be a lowercase UUID"))
    }
}

/// Validate a repo-relative file path supplied by the frontend (the file the
/// user clicked in the Files viewer). The path is joined onto a trusted
/// worktree cwd before being read, so it must not escape that directory:
/// reject empty, absolute paths, a leading `-`, any `..` path component, and
/// control characters. A plain `/` separator is allowed (paths have subdirs).
pub fn repo_rel_path(value: &str) -> Result<(), IpcError> {
    non_empty("file path", value)?;
    max_len(value, 4096, "file path is too long")?;
    if value.starts_with('/') || value.starts_with('\\') {
        return Err(invalid("file path must be relative to the worktree"));
    }
    no_leading_dash("file path", value)?;
    no_control("file path", value)?;
    // Reject `..` as a whole component on either separator — `a/../b`,
    // `../x`, `x/..` all escape the worktree.
    no_dotdot_component("file path", value, &['/', '\\'])
}

/// Shared body of [`tmux_name`] / [`tmux_name_lookup`] /
/// [`tmux_name_addressable`]: they differ only in whether `:` and `#` are
/// allowed (and, correspondingly, in the message).
///
/// `#` is refused only for a name tmux will CREATE: `new-session -s` and
/// `rename-session` expand tmux formats in it (`#{pid}`, `#H`, and `#(cmd)`
/// RUNS `cmd` on the host), so the session would come out under another
/// name than the row's. `-t` targets are not expanded, so an existing
/// session with a `#` in its name stays addressable.
fn tmux_name_with(value: &str, allow_colon: bool, allow_hash: bool) -> Result<(), IpcError> {
    non_empty("session name", value)?;
    no_leading_dash("session name", value)?;
    let bad = |c: char| {
        c.is_whitespace()
            || c.is_control()
            || c == '.'
            || (!allow_colon && c == ':')
            || (!allow_hash && c == '#')
    };
    if value.chars().any(bad) {
        return Err(invalid(match (allow_colon, allow_hash) {
            (true, _) => "session name must not contain whitespace, control characters, or '.'",
            (false, true) => {
                "session name must not contain whitespace, control characters, '.' or ':'"
            }
            (false, false) => {
                "session name must not contain whitespace, control characters, '.', ':' or '#'"
            }
        }));
    }
    Ok(())
}

/// The longest name [`tmux_name`] takes for a session fleet creates or
/// renames, in bytes. The lookup variants have no limit: a session that
/// already exists stays addressable.
pub const TMUX_NAME_MAX: usize = 240;

/// Validate a tmux session name. tmux forbids `.`, `:` and whitespace in
/// session names; we additionally reject control characters and a leading
/// `-` (which a `tmux -t <name>` target would parse as an option).
///
/// The name is checked *verbatim* — leading/trailing whitespace is rejected,
/// not trimmed away. A trimming validator would accept `" foo "` while the
/// rest of the pipeline (tmux create, DB store, `get_session` lookup) uses
/// the un-trimmed value, so a padded name would create a session later
/// commands could not find. The UI trims before calling in; only DevTools /
/// the MCP API reach here with padding, and they get a clear `E_INVALID`.
pub fn tmux_name(value: &str) -> Result<(), IpcError> {
    tmux_name_with(value, false, false)?;
    // A name is the row's key, rides in every row event and names the
    // staging folder `~/.claude-fleet/uploads/<name>`: over a file name's
    // 255 bytes a dropped file fails with "File name too long" (review
    // w16-5). A terminal's `--sh<N>` suffix must still fit.
    if value.len() > TMUX_NAME_MAX {
        return Err(invalid(format!(
            "session name is {} bytes; the limit is {TMUX_NAME_MAX}",
            value.len()
        )));
    }
    // A name ending `--sh<N>` is a shell terminal's (step 5.3), which every
    // session list leaves out: a session created under one would vanish.
    if crate::tmux::is_shell_terminal_name(value) {
        return Err(invalid(
            "session name must not end in --sh and a number; that suffix names a terminal",
        ));
    }
    // Add account's sign-in panes: every list leaves them out, and a sign-in
    // that finds one by its name reuses or kills it (review w37-6).
    if value.starts_with(crate::tmux::LOGIN_SESSION_PREFIX) {
        return Err(invalid(format!(
            "session name must not start with {}; that prefix names a sign-in pane",
            crate::tmux::LOGIN_SESSION_PREFIX
        )));
    }
    Ok(())
}

/// Validate a tmux session name used as a **lookup key**, not a creation
/// value. Mirrors `tmux_name` but additionally allows `:` so synthetic
/// `bg:<uuid>` rows (background agents and external interactive sessions
/// that have no tmux pane — see `Store::upsert_bg_session`) can be addressed. Still rejects whitespace,
/// control characters, `.`, and a leading `-` — none of those appear in any
/// row claude-fleet actually inserts, so a value containing them can only be
/// a malformed/hostile caller.
pub fn tmux_name_lookup(value: &str) -> Result<(), IpcError> {
    tmux_name_with(value, true, true)
}

/// Validate a tmux session name for operations that need a real tmux pane
/// (send-keys, capture, restart, rename, safe-kill…). Synthetic `bg:<uuid>`
/// rows (background agents and external interactive sessions — see
/// `Store::upsert_bg_session`) have no pane, so targeting one is rejected
/// with a dedicated `E_BG_SESSION` code and a pointer to the tool that works
/// for both kinds, instead of the generic (and misleading) `tmux_name`
/// character-set error.
/// Everything else follows `tmux_name`, except that a `#` is allowed: these
/// name an EXISTING pane through `-t`, which tmux does not format-expand.
pub fn tmux_name_addressable(value: &str) -> Result<(), IpcError> {
    if value.starts_with("bg:") {
        return Err(IpcError::new(
            codes::E_BG_SESSION,
            "this session runs outside tmux; use session_transcript to read it",
        ));
    }
    tmux_name_with(value, false, true)
}

/// Validate a session friendly-name (display label set by the in-session
/// agent via MCP). Display-only, but still passes through `serde_json` and
/// the row event bus — reject control chars and cap length so a runaway
/// agent can't ship megabytes through the event stream. Empty / whitespace-
/// only is allowed and means "clear" at the service layer.
pub fn friendly_name(value: &str) -> Result<(), IpcError> {
    if value.chars().count() > 80 {
        return Err(invalid("friendly name must be 80 characters or fewer"));
    }
    no_control("friendly name", value)
}

/// Validate a session's `--model` value: a Claude alias (`opus`,
/// `sonnet[1m]`), a full model id (`claude-opus-5-5`), or a provider slug
/// as Hermes takes it (`anthropic/claude-sonnet-5`, `qwen/qwen3:free`).
/// ASCII letters, digits, `.`, `_`, `-`, `[`, `]`, `/` and `:` only, at most
/// 64 characters, and never a leading `-` (an option parser would read it
/// as a flag). Every launch line shell-quotes it all the same.
pub fn claude_model(value: &str) -> Result<(), IpcError> {
    let ok = !value.is_empty()
        && value.len() <= 64
        && !value.starts_with('-')
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '[' | ']' | '/' | ':')
        });
    if ok {
        Ok(())
    } else {
        Err(invalid(
            "model must be a model alias or id (letters, digits, . _ - [ ] / :)",
        ))
    }
}

/// Validate a Claude credential profile name: the directory
/// `~/.claude-profiles/<name>` a session runs under as `CLAUDE_CONFIG_DIR`
/// (docs/accounts.md). A plain name, never a path: letters, digits, `_`
/// and `-`, starting with a letter or digit, at most 32 characters.
pub fn claude_profile(value: &str) -> Result<(), IpcError> {
    let ok = !value.is_empty()
        && value.len() <= 32
        && value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(invalid(
            "profile must be a name of up to 32 letters, digits, _ or -, starting with a letter or digit",
        ))
    }
}

/// The levels `claude --effort` takes at launch.
pub const EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Validate a `claude --effort` value: one of [`EFFORT_LEVELS`].
pub fn effort_level(value: &str) -> Result<(), IpcError> {
    if EFFORT_LEVELS.contains(&value) {
        Ok(())
    } else {
        Err(invalid(format!(
            "effort must be one of {}",
            EFFORT_LEVELS.join(", ")
        )))
    }
}

/// Validate that a free-form value (a `claude` prompt) is not empty or
/// whitespace-only. Use this alone for a positional that the call site places
/// after `--`: such a value may legitimately begin with `-` (a markdown list).
pub fn not_blank(label: &str, value: &str) -> Result<(), IpcError> {
    non_empty(label, value.trim())
}

/// Validate a value handed to a CLI as an option *value* or a positional the
/// CLI cannot take after `--` (`claude --bg --name <x>`, a project path).
/// It may contain anything a shell quote can carry — spaces,
/// unicode — but it must be non-blank and must not begin with `-`, since an
/// option parser would read `--foo` as a flag.
pub fn not_option_like(label: &str, value: &str) -> Result<(), IpcError> {
    not_blank(label, value)?;
    no_leading_dash(label, value)
}

/// Validate an absolute path on a remote host. This is the canonical rule for
/// a worktree checkout path — a worktree row's stored `path` as recorded by
/// the per-host scan (`service::worktrees::list_host_worktrees`) and
/// interpolated into a remote `git worktree add <path> …` target, or a
/// `worktree_path` reported by a hook body
/// (`service::hooks::validate_worktree_path`, which wraps
/// [`remote_worktree_path`] below to get `E_VALIDATE` instead of `E_INVALID`
/// for its 400 response). Shell-quoting (`quote`) stops command injection
/// but not `..` traversal escaping the intended tree, so that is rejected
/// here, along with a relative path, an oversized value, and control
/// characters. No existing validator fits: `path_component` checks a single
/// directory-name component, and `repo_rel_path` requires a *relative*
/// path — the opposite of what's needed here.
pub fn remote_abs_path(label: &str, value: &str) -> Result<(), IpcError> {
    non_empty(label, value)?;
    max_len(value, 4096, &format!("{label} must be 4096 bytes or fewer"))?;
    if !value.starts_with('/') {
        return Err(invalid(format!("{label} must be an absolute path")));
    }
    no_control(label, value)?;
    no_dotdot_component(label, value, &['/'])
}

/// [`remote_abs_path`] plus a `path_component` check on the path's basename —
/// the rule `service::hooks::validate_worktree_path` needs for a worktree
/// checkout path reported over the wire, where the final component also has
/// to be safe to use as a directory name (no leading `-`, no separator).
pub fn remote_worktree_path(label: &str, value: &str) -> Result<(), IpcError> {
    remote_abs_path(label, value)?;
    let name = std::path::Path::new(value)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| invalid(format!("{label} has no final component")))?;
    path_component("worktree name", name)
}

/// The furthest ahead a "not before" / "until" unix time may lie.
pub const MAX_AHEAD_SECS: i64 = 366 * 86_400;

/// `{label}` is a unix time in SECONDS no more than a year ahead of `now`.
/// A value in milliseconds (`Date.now()`) lies tens of thousands of years
/// out: it would be accepted and never come due (reviews w15-5, w16-4).
pub fn unix_seconds_ahead(label: &str, value: i64, now: i64) -> Result<(), IpcError> {
    if value > now.saturating_add(MAX_AHEAD_SECS) {
        return Err(IpcError::new(
            codes::E_VALIDATE,
            format!("{label} is unix seconds, not milliseconds: {value} is more than a year away"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_profile_takes_plain_names_only() {
        for ok in ["work", "Personal-2", "a", "team_max", &"x".repeat(32)] {
            assert!(claude_profile(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            "-work",
            "_work",
            "../x",
            "a/b",
            "~",
            "a b",
            "a'b",
            "$HOME",
            ".hidden",
            &"x".repeat(33),
        ] {
            assert_eq!(
                claude_profile(bad).unwrap_err().code,
                "E_INVALID",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn not_blank_accepts_leading_dash_rejects_whitespace_only() {
        assert!(not_blank("prompt", "- fix login\n- add test").is_ok());
        assert!(not_blank("prompt", "--foo").is_ok());
        for bad in ["", " ", "\n\t "] {
            let err = not_blank("prompt", bad).unwrap_err();
            assert_eq!(err.code, "E_INVALID", "{bad:?}");
            assert_eq!(err.message, "prompt must not be empty");
        }
    }

    #[test]
    fn not_option_like_rejects_blank_and_leading_dash() {
        assert!(not_option_like("prompt", "fix the login bug").is_ok());
        assert!(not_option_like("prompt", "multi\nline prompt").is_ok());
        assert!(not_option_like("path", "/home/me/proj").is_ok());
        assert!(not_option_like("prompt", "a - b").is_ok()); // dash inside is fine
        for bad in ["", "   ", "--foo", "-n", "--", "-"] {
            let err = not_option_like("prompt", bad).unwrap_err();
            assert_eq!(err.code, "E_INVALID", "{bad:?}");
            assert!(err.message.starts_with("prompt must"), "{}", err.message);
        }
    }

    #[test]
    fn host_alias_accepts_normal_aliases() {
        for ok in ["local", "mefistos", "host-1", "box.lan", "a_b"] {
            assert!(host_alias(ok).is_ok(), "{ok} should be valid");
        }
    }

    #[test]
    fn host_alias_rejects_option_injection() {
        // The headline attack: an alias parsed by ssh as an option.
        assert!(host_alias("-oProxyCommand=touch /tmp/x").is_err());
        assert!(host_alias("-tt").is_err());
        assert!(host_alias("").is_err());
        assert!(host_alias("has space").is_err());
        assert!(host_alias("semi;colon").is_err());
        assert!(host_alias("new\nline").is_err());
    }

    #[test]
    fn path_component_blocks_traversal() {
        assert!(path_component("repo", "claude-fleet").is_ok());
        assert!(path_component("repo", "..").is_err());
        assert!(path_component("repo", ".").is_err());
        assert!(path_component("owner", "../../etc").is_err());
        assert!(path_component("repo", "a/b").is_err());
        assert!(path_component("repo", "-rf").is_err());
        assert!(path_component("repo", "").is_err());
    }

    #[test]
    fn git_ref_allows_slash_but_blocks_options() {
        assert!(git_ref("main").is_ok());
        assert!(git_ref("feature/login").is_ok());
        assert!(git_ref("--upload-pack=evil").is_err());
        assert!(git_ref("a..b").is_err());
        assert!(git_ref("has space").is_err());
        assert!(git_ref("").is_err());
    }

    #[test]
    fn branch_name_follows_gits_rules() {
        for ok in ["main2", "feature/login", "fork-x", "a\"b", "v1.2"] {
            assert!(branch_name(ok).is_ok(), "{ok} should be valid");
        }
        for bad in [
            "x.lock", "a.lock/b", "a:b", "@", "a/", "a.", "/a", "a//b", "a@{1}", ".a", "a/.b",
            "a~1", "a^", "a?", "a*", "a[b", "a\\b", "a..b", "-a", "a b", "",
        ] {
            assert!(branch_name(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn repo_rel_path_accepts_normal_paths() {
        for ok in ["README.md", "src/lib/files.ts", "a/b/c/d.rs", ".gitignore"] {
            assert!(repo_rel_path(ok).is_ok(), "{ok} should be valid");
        }
    }

    #[test]
    fn repo_rel_path_blocks_traversal_and_absolute() {
        assert!(repo_rel_path("").is_err());
        assert!(repo_rel_path("/etc/passwd").is_err());
        assert!(repo_rel_path("../secrets").is_err());
        assert!(repo_rel_path("src/../../etc").is_err());
        assert!(repo_rel_path("a/..").is_err());
        assert!(repo_rel_path("-rf").is_err());
        assert!(repo_rel_path("bad\nname").is_err());
        // A `..` only as a substring of a real name is fine.
        assert!(repo_rel_path("src/my..file.ts").is_ok());
    }

    #[test]
    fn commit_hash_accepts_hex_rejects_junk() {
        assert!(commit_hash("a1b2c3d").is_ok());
        assert!(commit_hash("0123456789abcdef0123456789abcdef01234567").is_ok());
        assert!(commit_hash("ABC").is_err()); // uppercase not produced by git short hashes we use
        assert!(commit_hash("xyz").is_err()); // non-hex
        assert!(commit_hash("").is_err());
        assert!(commit_hash("-rf").is_err());
        assert!(commit_hash("123").is_err()); // too short (<4)
        assert!(commit_hash(&"a".repeat(41)).is_err()); // too long (>40)
    }

    #[test]
    fn claude_session_id_accepts_uuid_rejects_junk() {
        assert!(claude_session_id("550e8400-e29b-41d4-a716-446655440000").is_ok());
        assert!(claude_session_id("550E8400-E29B-41D4-A716-446655440000").is_err()); // uppercase
        assert!(claude_session_id("").is_err());
        assert!(claude_session_id("not-a-uuid").is_err());
        assert!(claude_session_id("550e8400e29b41d4a716446655440000").is_err()); // no hyphens
        assert!(claude_session_id("550e8400-e29b-41d4-a716-44665544000g").is_err()); // non-hex
        assert!(claude_session_id("'; rm -rf / #").is_err());
        assert!(claude_session_id(&"a".repeat(36)).is_err()); // right length, wrong shape
    }

    #[test]
    fn tmux_name_matches_tmux_rules() {
        assert!(tmux_name("dev-foo").is_ok());
        assert!(tmux_name("  dev-foo  ").is_err()); // padding rejected, not trimmed
        assert!(tmux_name("dev-foo ").is_err()); // trailing space
        assert!(tmux_name(" dev-foo").is_err()); // leading space
        assert!(tmux_name("has space").is_err());
        assert!(tmux_name("has.dot").is_err());
        assert!(tmux_name("has:colon").is_err());
        assert!(tmux_name("-leading").is_err());
        assert!(tmux_name("").is_err());
    }

    /// Review w16-5: a created or renamed session's name has a length
    /// limit; a lookup of an existing one has none.
    #[test]
    fn tmux_name_has_a_length_limit() {
        assert!(tmux_name(&"a".repeat(TMUX_NAME_MAX)).is_ok());
        let long = "a".repeat(TMUX_NAME_MAX + 1);
        assert_eq!(tmux_name(&long).unwrap_err().code, codes::E_INVALID);
        assert!(tmux_name_lookup(&long).is_ok());
        assert!(tmux_name_addressable(&long).is_ok());
    }

    #[test]
    fn tmux_name_rejects_tmux_format_sequences() {
        // tmux expands these in a NEW name; `#(...)` runs a command.
        for bad in ["a#{pid}", "x#(id)", "a#Hb", "fix#1"] {
            assert!(tmux_name(bad).is_err(), "{bad}");
        }
        // An existing pane is addressed through `-t`, which does not expand.
        assert!(tmux_name_addressable("fix#1").is_ok());
        assert!(tmux_name_lookup("fix#1").is_ok());
        assert!(tmux_name("dev-foo").is_ok());
    }

    #[test]
    fn tmux_name_lookup_accepts_bg_uuid_rows() {
        // The canonical `bg:<uuid>` form from `upsert_bg_session` — must pass.
        assert!(
            tmux_name_lookup("bg:550e8400-e29b-41d4-a716-446655440000").is_ok(),
            "bg: synthetic rows must be addressable"
        );
        // Plain (non-bg) names still pass — this validator is a superset of
        // `tmux_name` for lookups, not a separate dialect.
        assert!(tmux_name_lookup("dev-foo").is_ok());
        assert!(tmux_name_lookup("dev-martin-janci-claude-fleet--feat-test").is_ok());
    }

    #[test]
    fn tmux_name_lookup_keeps_the_other_safety_checks() {
        // Whitespace, control chars, '.', leading '-', and empty are all
        // still rejected — only the ':' restriction was relaxed.
        assert!(tmux_name_lookup("").is_err());
        assert!(tmux_name_lookup("-leading").is_err());
        assert!(tmux_name_lookup("has space").is_err());
        assert!(tmux_name_lookup("has\ttab").is_err());
        assert!(tmux_name_lookup("has.dot").is_err());
        assert!(tmux_name_lookup("has\nnewline").is_err());
    }

    #[test]
    fn tmux_name_addressable_rejects_bg_rows_with_typed_error() {
        let err = tmux_name_addressable("bg:550e8400-e29b-41d4-a716-446655440000")
            .expect_err("bg rows have no tmux pane");
        assert_eq!(err.code, "E_BG_SESSION");
        // Kind-neutral: a `bg:` row may be a background agent OR an external
        // interactive session, which kill_session refuses — so the message
        // must not point at kill_session.
        assert_eq!(
            err.message,
            "this session runs outside tmux; use session_transcript to read it"
        );
        // Plain names behave exactly like `tmux_name`.
        assert!(tmux_name_addressable("dev-foo").is_ok());
        assert!(tmux_name_addressable("has:colon").is_err()); // non-bg colon still E_INVALID
        assert!(tmux_name_addressable("").is_err());
    }

    #[test]
    fn friendly_name_accepts_normal_labels_and_empty() {
        assert!(friendly_name("").is_ok()); // empty is "clear"
        assert!(friendly_name("   ").is_ok()); // whitespace = clear at service layer
        assert!(friendly_name("add friendly name to sessions").is_ok());
        assert!(friendly_name("fix: login redirect (issue #42)").is_ok());
        // Unicode counted by chars(), not bytes — a 40-emoji label is fine.
        assert!(friendly_name(&"🏷".repeat(40)).is_ok());
        // Exactly 80 chars is the cap.
        assert!(friendly_name(&"a".repeat(80)).is_ok());
    }

    #[test]
    fn friendly_name_rejects_too_long_and_control_chars() {
        assert!(friendly_name(&"a".repeat(81)).is_err());
        assert!(friendly_name("line one\nline two").is_err()); // \n is control
        assert!(friendly_name("with\ttab").is_err());
        assert!(friendly_name("bell\x07").is_err());
    }

    #[test]
    fn remote_abs_path_accepts_normal_absolute_paths() {
        for ok in [
            "/home/u/projects/github.com/o/r",
            "/home/u/projects/github.com/o/r/.worktrees/feat",
            "/",
        ] {
            assert!(
                remote_abs_path("worktree path", ok).is_ok(),
                "{ok} should be valid"
            );
        }
    }

    #[test]
    fn remote_abs_path_rejects_empty() {
        let err = remote_abs_path("worktree path", "").unwrap_err();
        assert_eq!(err.code, "E_INVALID");
    }

    #[test]
    fn remote_abs_path_rejects_too_long() {
        let value = format!("/{}", "a".repeat(4096));
        let err = remote_abs_path("worktree path", &value).unwrap_err();
        assert_eq!(err.code, "E_INVALID");
    }

    #[test]
    fn remote_abs_path_rejects_relative() {
        let err = remote_abs_path("worktree path", "relative/path").unwrap_err();
        assert_eq!(err.code, "E_INVALID");
    }

    #[test]
    fn remote_abs_path_rejects_dotdot_component() {
        for bad in ["/a/../etc", "/a/b/.."] {
            let err = remote_abs_path("worktree path", bad).unwrap_err();
            assert_eq!(err.code, "E_INVALID", "{bad}");
        }
    }

    #[test]
    fn remote_abs_path_rejects_control_chars() {
        let err = remote_abs_path("worktree path", "/a\nb").unwrap_err();
        assert_eq!(err.code, "E_INVALID");
    }

    #[test]
    fn remote_worktree_path_accepts_absolute_clean_paths() {
        assert!(remote_worktree_path("worktree_path", "/home/u/proj/.worktrees/feat").is_ok());
        assert!(
            remote_worktree_path("worktree_path", "/home/u/proj/.worktrees/feat-x.y_z").is_ok()
        );
    }

    #[test]
    fn remote_worktree_path_rejects_relative_traversal_control_and_bad_basename() {
        for bad in [
            "",
            "relative/path",
            "~/proj/.worktrees/feat",
            "/home/u/proj/../../etc",
            "/home/u/proj/.worktrees/..",
            "/home/u/proj/.worktrees/bad\nname",
            "/home/u/proj/.worktrees/-rf",
        ] {
            let err = remote_worktree_path("worktree_path", bad).expect_err(bad);
            assert_eq!(err.code, "E_INVALID", "{bad}");
        }
    }

    #[test]
    fn a_time_in_milliseconds_is_refused_and_a_year_ahead_is_not() {
        let now = 1_795_514_400;
        assert!(unix_seconds_ahead("not_before", now + 3600, now).is_ok());
        assert!(unix_seconds_ahead("not_before", now + MAX_AHEAD_SECS, now).is_ok());
        assert!(unix_seconds_ahead("not_before", 5, now).is_ok());
        let e = unix_seconds_ahead("not_before", now * 1000, now).unwrap_err();
        assert_eq!(e.code, codes::E_VALIDATE);
        assert!(e.message.contains("not milliseconds"), "{}", e.message);
    }
}
