//! Standalone worktree management: list worktrees with their "occupied by an
//! alive Claude session" status, and delete a worktree off the remote host +
//! drop the DB row. Refuses to delete an occupied worktree unless `force` is
//! passed.

use crate::ipc_error::lock;
use crate::ipc_error::{codes, IpcError};
use crate::shell::quote;
use crate::ssh::{SshClient, SshExec};
use crate::store::{Store, WorktreeRow};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One worktree row with its alive-session occupants attached. `occupants`
/// is empty when the worktree is free to delete.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeOccupancy {
    pub worktree: WorktreeRow,
    #[serde(default)]
    pub occupants: Vec<WorktreeOccupant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeOccupant {
    pub host_alias: String,
    pub tmux_name: String,
    /// The occupant's `sessions` row (multi-user M1, T8d).
    ///
    /// Carried for two reasons, and both are the fence rather than the
    /// feature. `mcp::tools::repo`'s `list_worktrees` needs the ROW to ask
    /// `sees_session_row`, because an occupant is a private session's host and
    /// tmux name — and a tmux name in this fleet is a branch or a ticket key,
    /// which spec §4.3 calls content. And with all three keys present the
    /// shape is finally one `view_scope::looks_like_session_row` recognises
    /// (`host_alias` + `tmux_name` + `session_id`), so T8's result gate is a
    /// net under it too instead of walking straight past a projection that
    /// happened to spell the id nothing at all.
    ///
    /// `#[serde(default)]` so an older hub's answer still parses, where it
    /// reads `0` — an id no row has.
    #[serde(default)]
    pub session_id: i64,
}

#[derive(Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "ListWorktreesParams")]
pub struct ListWorktreesArgs {
    /// Restrict to one project; omit for every worktree across the fleet.
    pub project_id: Option<i64>,
}

pub fn list_worktrees(
    args: ListWorktreesArgs,
    store: &Mutex<Store>,
) -> Result<Vec<WorktreeOccupancy>, IpcError> {
    let s = lock(store)?;
    // One joined query (`Store::worktree_occupancy`) instead of one query per
    // project plus one per worktree.
    s.worktree_occupancy(args.project_id)
        .map_err(IpcError::from)
}

#[derive(Serialize, Deserialize)]
pub struct ListHostWorktreesArgs {
    pub host_alias: String,
    pub project_id: i64,
}

/// The worktrees of one project as they exist on one host.
///
/// `Deserialize` as well as `Serialize`: the desktop in hub-client mode
/// parses this back out of the hub's `list_host_worktrees` answer, so both
/// arms of the command hand the frontend the same type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostWorktrees {
    pub host_alias: String,
    pub project_id: i64,
    /// `false` when the project root is not a git checkout on the host yet
    /// (`new_session` clones on first use).
    pub cloned: bool,
    /// Host-scoped rows, `main` first, then by name.
    pub worktrees: Vec<WorktreeRow>,
}

/// Printed by the scan script instead of `root <path>` + porcelain when the
/// project root is not a git checkout on the host yet.
const NOT_CLONED_MARKER: &str = "__NOT_CLONED__";

/// Prefixes the scan script's `origin` line, printed before its `root ` line
/// when the checkout has an `origin`: the remote read that backfills
/// `ProjectRow::github_origin` for a row the local scan never sees.
const ORIGIN_MARKER: &str = "__FLEET_ORIGIN__ ";

/// The checkout's `origin`, from the scan script's [`ORIGIN_MARKER`] line
/// ahead of its `root ` line, when it names a github.com repository.
/// Whether the GitHub URL `origin` names `owner/repo` (case-insensitively).
fn origin_names(origin: &str, owner: &str, repo: &str) -> bool {
    crate::repo_url::parse_repo_url(origin)
        .is_some_and(|(o, r)| o.eq_ignore_ascii_case(owner) && r.eq_ignore_ascii_case(repo))
}

fn scan_github_origin(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .take_while(|l| !l.starts_with("root /"))
        .find_map(|l| l.strip_prefix(ORIGIN_MARKER))
        .and_then(crate::repo_url::github_origin)
}

/// Wall clock for the remote `git worktree list` (a cold ControlMaster plus
/// a login shell; git itself is instant).
const SCAN_WALL_CLOCK: Duration = Duration::from_secs(15);

/// Split the scan script's stdout into the canonical root reported by its
/// `root <path>` line (git's own canonicalization of the project root via
/// `rev-parse --show-toplevel` — the same one `worktree list --porcelain`
/// uses for entry paths, so this is what entry paths must be compared
/// against under a symlinked root) and the remaining
/// `git worktree list --porcelain` text. The `root ` line is normally first,
/// but a login shell can prepend a banner (e.g. a provider MOTD), so this
/// scans for the first line that starts with `root ` rather than requiring
/// it to be line 1. A candidate value must start with `/` to be accepted —
/// otherwise an unrelated MOTD line such as "root login is disabled" would
/// be mistaken for the marker. `None` when no such line is found or its
/// value is empty (a malformed or unexpected scan).
fn split_scan_output(stdout: &str) -> Option<(String, &str)> {
    let mut offset = 0usize;
    for line in stdout.split('\n') {
        if let Some(root) = line.strip_prefix("root ") {
            let root = root.trim();
            if root.starts_with('/') {
                let rest_start = offset + line.len() + 1;
                let rest = stdout.get(rest_start..).unwrap_or("");
                return Some((root.to_string(), rest));
            }
        }
        offset += line.len() + 1;
    }
    None
}

/// Map `git worktree list --porcelain` of the checkout at `root` (the
/// CANONICAL root, i.e. what `git rev-parse --show-toplevel` reports — see
/// [`split_scan_output`]) to `(name, path, branch)` triples. Bare and
/// prunable entries are dropped first (nothing can run in them). The main
/// worktree is the entry whose path equals `root`; if none matches exactly
/// (a normalization difference), the FIRST remaining entry is treated as
/// main, since `git worktree list` always lists it first. Every other entry
/// is named by `projects::worktree_name_for_path` (its directory name; the
/// path below the worktree marker joined with `-` for a nested one). Two entries that would collide on
/// name (two worktrees named e.g. `feat` under different parent dirs) keep
/// only the first; the rest are dropped with a `tracing::warn!` — the
/// returned list never has two entries with the same name.
pub fn rows_from_porcelain(root: &str, porcelain: &str) -> Vec<(String, String, Option<String>)> {
    let root = root.trim_end_matches('/');
    let entries: Vec<_> = crate::service::repair::parse_porcelain(porcelain)
        .into_iter()
        .filter(|w| !w.bare && !w.prunable)
        .collect();
    let main_path: Option<String> = entries
        .iter()
        .map(|w| w.path.trim_end_matches('/').to_string())
        .find(|p| p == root)
        .or_else(|| {
            entries
                .first()
                .map(|w| w.path.trim_end_matches('/').to_string())
        });

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for w in entries {
        let path = w.path.trim_end_matches('/').to_string();
        let name = if Some(&path) == main_path.as_ref() {
            "main".to_string()
        } else {
            let Some(name) = crate::projects::worktree_name_for_path(&path) else {
                continue;
            };
            name
        };
        if !seen.insert(name.clone()) {
            tracing::warn!(
                name = %name,
                path = %path,
                "[worktrees] duplicate worktree name from `git worktree list --porcelain`; keeping the first occurrence"
            );
            continue;
        }
        out.push((name, path, w.branch));
    }
    out
}

/// Production entry point: the shared SSH client.
pub async fn list_host_worktrees(
    args: ListHostWorktreesArgs,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<HostWorktrees, IpcError> {
    list_host_worktrees_with(args, store, &**ssh).await
}

/// List `project_id`'s worktrees on `host_alias`. `local` answers from the
/// DB (the project scan owns those rows). A remote host is scanned with one
/// `git worktree list --porcelain` over SSH; the result is written back as
/// that host's rows (`upsert_worktree_on` + prune of unlisted rows) so the
/// ids are stable for `new_session`'s `worktree_id`.
pub async fn list_host_worktrees_with(
    args: ListHostWorktreesArgs,
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
) -> Result<HostWorktrees, IpcError> {
    let host = args.host_alias.as_str();
    let pid = args.project_id;
    // The full alias check, not just `ensure_local_allowed`: this is now also
    // an MCP tool, so the alias can come from a paired client rather than
    // from a host chip the app drew itself.
    crate::validate::host_alias(host)?;
    if host == crate::service::projects::LOCAL_HOST {
        let s = lock(store)?;
        // Resolve the project first, exactly as the remote branch does below:
        // an id that names no project is `E_NOTFOUND` on both branches, not
        // an empty list on one of them.
        crate::service::sessions::fetch_owner_repo(&s, pid)?;
        let worktrees = s.list_worktrees_for_project(pid)?;
        return Ok(HostWorktrees {
            host_alias: host.to_string(),
            project_id: pid,
            cloned: true,
            worktrees: sort_main_first(worktrees),
        });
    }
    // Everything the remote path needs, under one short lock.
    let (owner, repo, base, layout) = {
        let s = lock(store)?;
        let (owner, repo) = crate::service::sessions::fetch_owner_repo(&s, pid)?;
        (
            owner,
            repo,
            crate::service::projects::project_base_for(&s, host),
            crate::service::projects::layout(&s),
        )
    };
    let (root, _) =
        crate::service::repair::resolve_remote_paths(ssh, host, &base, layout, &owner, &repo, None)
            .await?;
    // `root` is the LOGICAL path this side resolved (may traverse a
    // symlink); git reports worktree entries by realpath, so the script
    // reports the canonical root itself (`git rev-parse --show-toplevel`,
    // git's own canonicalization) as its `root ` line, and entries are
    // compared against that, not against `root`. The probe is
    // `git … rev-parse --show-toplevel` rather than `--git-dir` (or a
    // `[ -d …/.git ]` test): `--git-dir` merely proves `root` is INSIDE some
    // git repo, which is also true when `root` is a git-tracked directory
    // nested under an unrelated parent checkout — that would wrongly cache
    // the parent repo's worktrees as this project's. `--show-toplevel`
    // resolves to the checkout's actual top level (its own, even inside a
    // linked worktree or a submodule), so requiring it to identify the SAME
    // directory as `root` confirms `root` really IS a checkout root, not
    // merely inside one. The comparison is `-ef` (same device+inode), not a
    // string compare of `pwd -P` output: a case-insensitive filesystem (the
    // macOS default) would otherwise report `$top` and `root`'s realpath as
    // unequal strings for `REPO` vs on-disk `repo`, wrongly treating a valid
    // checkout as not-cloned.
    //
    // The checkout's `origin` comes along (before the `root ` line, so the
    // porcelain after it is untouched): a row that predates migration 207,
    // or whose checkouts all live on remote hosts, gets its GitHub origin
    // from here, since the local scan never reads it.
    let q_root = quote(&root);
    let script = format!(
        "top=$(git -C {q_root} rev-parse --show-toplevel 2>/dev/null); if [ -n \"$top\" ] && [ \"$top\" -ef {q_root} ]; then o=$(git -C {q_root} remote get-url origin 2>/dev/null) && echo \"{origin}$o\"; echo \"root $top\"; git -C {q_root} worktree list --porcelain; else echo {marker}; fi",
        origin = ORIGIN_MARKER,
        marker = NOT_CLONED_MARKER,
    );
    let quoted = quote(&script);
    let out = ssh
        .run(host, &["bash", "-lc", &quoted], SCAN_WALL_CLOCK)
        .await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stderr = if stderr.is_empty() {
            "(no stderr)".to_string()
        } else {
            stderr
        };
        // `SshExec` contract: an unreachable host is ssh exiting 255 with the
        // connect error on stderr, not an `Err` — surface it as a transport
        // failure distinct from the checkout itself being broken.
        return Err(if out.status.code() == Some(255) {
            IpcError::new(codes::E_SSH, format!("ssh to {host} failed: {stderr}"))
        } else {
            IpcError::new(
                codes::E_GIT_SETUP,
                format!("couldn't list worktrees of {owner}/{repo} on {host}: {stderr}"),
            )
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.lines().any(|l| l.trim() == NOT_CLONED_MARKER) {
        return Ok(HostWorktrees {
            host_alias: host.to_string(),
            project_id: pid,
            cloned: false,
            worktrees: Vec::new(),
        });
    }
    let Some((canonical_root, porcelain)) = split_scan_output(&stdout) else {
        return Err(IpcError::new(
            codes::E_GIT_SETUP,
            format!(
                "couldn't parse the worktree scan of {owner}/{repo} on {host}: missing root line"
            ),
        ));
    };
    let found = rows_from_porcelain(&canonical_root, porcelain);
    if found.is_empty() {
        return Err(IpcError::new(
            codes::E_GIT_SETUP,
            format!("worktree scan of {owner}/{repo} on {host} produced no worktrees"),
        ));
    }
    // A mid-loop error below (an upsert failing) leaves whatever rows it
    // already wrote in place and never reaches the prune call; the next scan
    // is idempotent (`delete_host_worktrees_not_in`'s contract) and retries
    // whatever this one left behind.
    let worktrees = {
        let s = lock(store)?;
        let mut rows = Vec::with_capacity(found.len());
        let mut names = Vec::with_capacity(found.len());
        for (name, path, branch) in &found {
            let id = s.upsert_worktree_on(host, pid, name, path, branch.as_deref())?;
            if let Some(row) = s.get_worktree_row(id)? {
                rows.push(row);
            }
            names.push(name.clone());
        }
        s.delete_host_worktrees_not_in(host, pid, &names)?;
        // Only ever fills a missing origin: what the local scan recorded,
        // or an earlier read, stays. And only with the project's own
        // repository: under the flat layout the checkout at this path can
        // be another project's (a fork's upstream), and its origin must
        // not become this project's identity for good (review r5-02-3).
        if let Some(origin) = scan_github_origin(&stdout).filter(|o| origin_names(o, &owner, &repo))
        {
            s.fill_project_github_origin(pid, &origin)?;
        }
        rows
    };
    Ok(HostWorktrees {
        host_alias: host.to_string(),
        project_id: pid,
        cloned: true,
        worktrees: sort_main_first(worktrees),
    })
}

fn sort_main_first(mut rows: Vec<WorktreeRow>) -> Vec<WorktreeRow> {
    rows.sort_by(|a, b| {
        (a.name != "main")
            .cmp(&(b.name != "main"))
            .then_with(|| a.name.cmp(&b.name))
    });
    rows
}

#[derive(Serialize, Deserialize)]
pub struct DeleteWorktreeArgs {
    pub worktree_id: i64,
    /// Bypass the alive-session occupant guard. The git-level dirty/conflict
    /// check still applies. Off by default.
    #[serde(default)]
    pub force: bool,
}

/// Delete a worktree on the remote host (via `git worktree remove`) and drop
/// the DB row. Refuses if any alive session is currently attached to the
/// worktree unless `force == true`.
///
/// Errors with `E_WORKTREE_BUSY` (occupied), `E_NOTFOUND` (no such row),
/// or `E_GIT` (git command failed — typically dirty tree or untracked files).
pub async fn delete_worktree(
    args: DeleteWorktreeArgs,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<(), IpcError> {
    // Resolve everything we need under one lock; the SSH call below runs
    // off-lock.
    let (worktree_path, project_base_path, host_alias) = {
        let s = lock(store)?;
        let wt = s.get_worktree_row(args.worktree_id)?.ok_or_else(|| {
            IpcError::new(
                codes::E_NOTFOUND,
                format!("worktree {} not found", args.worktree_id),
            )
        })?;
        // A remote host's row names a checkout on that host, reported by its
        // EnterWorktree hook; the `git -C <local project base>` below would
        // aim at the wrong filesystem. Its ExitWorktree hook removes it.
        if wt.host_alias != crate::service::projects::LOCAL_HOST {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!(
                    "worktree {} is a checkout on host {}; remove it there (ExitWorktree)",
                    wt.id, wt.host_alias
                ),
            ));
        }
        if !args.force {
            // Running sessions, and lost ones waiting for a Restore
            // (review w11-6): after a reboot the tree looked free, the
            // delete went through, and Restore had nothing to start in.
            let occupants = s.sessions_holding_worktree(wt.id)?;
            if occupants > 0 {
                // A COUNT, never the names (multi-user M1, T7). This message
                // used to list `host/tmux_name` per occupant, and a tmux name
                // is a branch or a ticket key — content by spec §4.3 — in an
                // error string, which the result gate cannot reach (it
                // rewrites JSON, not prose). The caller that may act on those
                // rows learns which they are from `list_sessions`, where the
                // person fence applies; a caller that may not learns only
                // that the tree is busy.
                return Err(IpcError::new(
                    codes::E_WORKTREE_BUSY,
                    if s.alive_sessions_for_worktree(wt.id)?.len() as i64 == occupants {
                        format!("worktree is in use by {occupants} running session(s)")
                    } else {
                        format!(
                            "worktree is in use by {occupants} running or lost (restorable) \
                             session(s)"
                        )
                    },
                ));
            }
        }
        let proj_base = s.project_base_path(wt.project_id)?.ok_or_else(|| {
            IpcError::new(
                codes::E_NOTFOUND,
                format!("project {} for worktree has no base path", wt.project_id),
            )
        })?;
        // Pick a host to run `git worktree remove` on. Prefer any session's
        // host (alive or not) so we hit the box where the worktree lives;
        // fall back to "local" when no session row remembers it.
        let host = s
            .alive_sessions_for_worktree(wt.id)?
            .first()
            .map(|(h, _)| h.clone())
            .unwrap_or_else(|| "local".to_string());
        (wt.path, proj_base, host)
    };

    // Run `git worktree remove`. No --force: respect uncommitted work. The
    // user can pass `force=true` for the occupant check, but the git-level
    // dirty guard is intentional — we never want to silently lose work.
    let cmd = format!(
        "git -C {} worktree remove {}",
        quote(&project_base_path),
        quote(&worktree_path)
    );
    let out = crate::ssh::run_shell(
        ssh.as_ref(),
        &host_alias,
        &cmd,
        std::time::Duration::from_secs(30),
    )
    .await?;
    if !out.status.success() {
        return Err(IpcError::new(
            codes::E_GIT,
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }

    // Resolve the fingerprint keys before taking the lock: canonicalizing a
    // local path touches the filesystem (it can hang on a dead NFS mount).
    let fp_keys = Store::fingerprint_keys_of_worktree(store, args.worktree_id);
    let s = lock(store)?;
    s.delete_worktree(args.worktree_id, &fp_keys)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A remote host's row (from its EnterWorktree hook) is never removed
    /// through the local project base: refused before any git runs, row kept.
    #[tokio::test]
    async fn delete_worktree_refuses_a_remote_hosts_row() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let id = {
            let s = store.lock().unwrap();
            let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
            s.upsert_worktree_on("vps", pid, "feat", "/home/u/r/.worktrees/feat", None)
                .unwrap()
        };
        let ssh = Arc::new(SshClient::new());
        let err = delete_worktree(
            DeleteWorktreeArgs {
                worktree_id: id,
                force: true,
            },
            &store,
            &ssh,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "E_INVALID");
        assert!(store
            .lock()
            .unwrap()
            .get_worktree_row(id)
            .unwrap()
            .is_some());
    }
    use crate::store::Store;

    #[test]
    fn list_worktrees_reports_no_occupants_for_empty_db() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let out = list_worktrees(ListWorktreesArgs { project_id: None }, &store).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn list_worktrees_flags_alive_session_occupant() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let pid;
        let wid;
        {
            let s = store.lock().unwrap();
            s.upsert_host("alpha").unwrap();
            pid = s.upsert_project("o", "r", "/p").unwrap();
            wid = s
                .upsert_worktree(pid, "feat", "/p/.worktrees/feat", None)
                .unwrap();
            let sid = s
                .upsert_session("sess", "alpha", Some(pid), Some(wid), 0, 0, "running", None)
                .unwrap();
            // sanity
            assert!(sid > 0);
        }
        let out = list_worktrees(ListWorktreesArgs { project_id: None }, &store).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].worktree.id, wid);
        assert_eq!(out[0].occupants.len(), 1);
        assert_eq!(out[0].occupants[0].tmux_name, "sess");
    }

    #[test]
    fn split_scan_output_finds_root_line_after_a_banner() {
        let (root, rest) =
            split_scan_output("Welcome to vps\nroot /home/u/r\nworktree /home/u/r\n\n").unwrap();
        assert_eq!(root, "/home/u/r");
        assert_eq!(rest, "worktree /home/u/r\n\n");
    }

    #[test]
    fn split_scan_output_no_root_line_is_none() {
        assert!(
            split_scan_output("worktree /home/u/r\nHEAD 1\nbranch refs/heads/main\n\n").is_none()
        );
    }

    #[test]
    fn split_scan_output_empty_root_value_is_none() {
        assert!(split_scan_output("root \nworktree /home/u/r\n\n").is_none());
    }

    #[test]
    fn split_scan_output_root_as_last_line_with_no_trailing_newline_has_empty_rest() {
        let (root, rest) = split_scan_output("root /home/u/r").unwrap();
        assert_eq!(root, "/home/u/r");
        assert_eq!(rest, "");
    }

    #[test]
    fn split_scan_output_tolerates_a_multibyte_banner_line() {
        let (root, rest) =
            split_scan_output("Vítejte\nroot /home/u/r\nworktree /home/u/r\n\n").unwrap();
        assert_eq!(root, "/home/u/r");
        assert_eq!(rest, "worktree /home/u/r\n\n");
    }

    /// A MOTD line that happens to start with `root ` but isn't a path (no
    /// leading `/`) is skipped in favor of the real `root <path>` line that
    /// follows it, rather than being mistaken for the marker.
    #[test]
    fn split_scan_output_skips_a_root_login_is_disabled_motd_line() {
        let (root, rest) =
            split_scan_output("root login is disabled\nroot /home/u/r\nworktree /home/u/r\n\n")
                .unwrap();
        assert_eq!(root, "/home/u/r");
        assert_eq!(rest, "worktree /home/u/r\n\n");
    }

    use crate::ssh_fake::{FakeSsh, Match, Reply};

    const PORCELAIN: &str = "worktree /home/u/projects/github.com/o/r\nHEAD 1111\nbranch refs/heads/main\n\nworktree /home/u/projects/github.com/o/r/.claude/worktrees/feat\nHEAD 2222\nbranch refs/heads/feature/feat\n\nworktree /home/u/projects/github.com/o/r/.claude/worktrees/det\nHEAD 3333\ndetached\n\nworktree /home/u/projects/github.com/o/r.git\nbare\n\nworktree /home/u/projects/github.com/o/r/.claude/worktrees/stale\nHEAD 4444\nbranch refs/heads/stale\nprunable gitdir file points to non-existent location\n";

    #[test]
    fn rows_from_porcelain_maps_root_to_main_and_skips_bare_and_prunable() {
        let rows = rows_from_porcelain("/home/u/projects/github.com/o/r", PORCELAIN);
        let names: Vec<(&str, Option<&str>)> = rows
            .iter()
            .map(|(n, _, b)| (n.as_str(), b.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("main", Some("main")),
                ("feat", Some("feature/feat")),
                ("det", None),
            ]
        );
        assert_eq!(
            rows[1].1,
            "/home/u/projects/github.com/o/r/.claude/worktrees/feat"
        );
    }

    /// A root with a trailing slash still matches the (slash-free) entry
    /// path git reports, so the root worktree is still named `main`.
    #[test]
    fn rows_from_porcelain_root_with_trailing_slash_still_maps_to_main() {
        let porcelain = "worktree /r\nHEAD 1\nbranch refs/heads/main\n\n";
        assert_eq!(rows_from_porcelain("/r/", porcelain)[0].0, "main");
    }

    /// `main` is detected by comparing against the CANONICAL root (what the
    /// host's scan reports via `git rev-parse --show-toplevel`), not the
    /// logical `~/projects/...` path a caller may have resolved — the
    /// scenario a symlinked projects root produces.
    #[test]
    fn rows_from_porcelain_detects_main_via_the_canonical_root() {
        let porcelain = "worktree /mnt/sda4/projects/github.com/o/r\nHEAD 1\nbranch refs/heads/main\n\nworktree /mnt/sda4/projects/github.com/o/r/.claude/worktrees/feat\nHEAD 2\nbranch refs/heads/feat\n\n";
        let rows = rows_from_porcelain("/mnt/sda4/projects/github.com/o/r", porcelain);
        let names: Vec<&str> = rows.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, vec!["main", "feat"]);
    }

    /// Two worktrees that share a basename (`.worktrees/feat` and
    /// `.claude/worktrees/feat`, the two layouts the ecosystem uses) collide
    /// on name; the first occurrence (git's own listing order) wins and the
    /// second is dropped, never silently overwriting the first in the map.
    #[test]
    fn rows_from_porcelain_dedupes_by_name_keeping_the_first() {
        let porcelain = "worktree /r\nHEAD 1\nbranch refs/heads/main\n\nworktree /r/.worktrees/feat\nHEAD 2\nbranch refs/heads/a\n\nworktree /r/.claude/worktrees/feat\nHEAD 3\nbranch refs/heads/b\n\n";
        let rows = rows_from_porcelain("/r", porcelain);
        let names: Vec<&str> = rows.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, vec!["main", "feat"], "the later `feat` is dropped");
        assert_eq!(rows[1].1, "/r/.worktrees/feat", "first occurrence wins");
        assert_eq!(rows[1].2.as_deref(), Some("a"));
    }

    /// A checkout nested below the marker (`.worktrees/feat/imports`, as a
    /// `feat/imports` worktree was once created) is named `feat-imports`,
    /// the name its row carries, not its last component.
    #[test]
    fn rows_from_porcelain_names_a_nested_checkout_by_its_path_below_the_marker() {
        let porcelain = "worktree /r\nHEAD 1\nbranch refs/heads/main\n\nworktree /r/.worktrees/feat/imports\nHEAD 2\nbranch refs/heads/feat/imports\n\n";
        let rows = rows_from_porcelain("/r", porcelain);
        assert_eq!(rows[1].0, "feat-imports");
        assert_eq!(rows[1].1, "/r/.worktrees/feat/imports");
        assert_eq!(rows[1].2.as_deref(), Some("feat/imports"));
    }

    #[tokio::test]
    async fn list_host_worktrees_scans_the_host_and_caches_rows() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let pid = {
            let s = store.lock().unwrap();
            let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
            // A stale remote row the scan will not report, and a local row.
            s.upsert_worktree_on(
                "vps",
                pid,
                "old",
                "/home/u/projects/github.com/o/r/.claude/worktrees/old",
                None,
            )
            .unwrap();
            s.upsert_worktree(
                pid,
                "local-only",
                "/p/o/r/.claude/worktrees/local-only",
                Some("x"),
            )
            .unwrap();
            pid
        };
        let fake = FakeSsh::new();
        fake.with_home("/home/u").on(
            Match::script_contains("worktree list --porcelain"),
            Reply::ok(&format!(
                "root /home/u/projects/github.com/o/r\n{PORCELAIN}"
            )),
        );

        let out = list_host_worktrees_with(
            ListHostWorktreesArgs {
                host_alias: "vps".into(),
                project_id: pid,
            },
            &store,
            &fake,
        )
        .await
        .unwrap();

        assert!(out.cloned);
        let names: Vec<&str> = out.worktrees.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["main", "det", "feat"],
            "main first, then by name"
        );
        assert!(out.worktrees.iter().all(|w| w.host_alias == "vps"));
        assert_eq!(out.worktrees[2].branch.as_deref(), Some("feature/feat"));
        let script = fake.calls_for("vps").last().unwrap().script().unwrap();
        assert!(
            script.contains("git -C '/home/u/projects/github.com/o/r' rev-parse --show-toplevel"),
            "{script}"
        );
        assert!(
            script.contains("git -C '/home/u/projects/github.com/o/r' worktree list --porcelain"),
            "{script}"
        );
        // Cached: rows exist with stable ids; the stale row is gone; local untouched.
        let s = store.lock().unwrap();
        let cached = s.list_worktrees_on_host("vps").unwrap();
        assert_eq!(cached.len(), 3);
        assert!(cached.iter().all(|w| w.name != "old"));
        assert_eq!(s.list_worktrees_for_project(pid).unwrap().len(), 1);
    }

    /// The scan reads the host checkout's `origin` and records it on a row
    /// that has none (one from before migration 207, or whose checkouts the
    /// local scan never sees), but never replaces one already recorded, and
    /// a non-GitHub origin records nothing.
    #[tokio::test]
    async fn list_host_worktrees_backfills_a_missing_github_origin_only() {
        let root = "/home/u/projects/github.com/o/r";
        let scan = |origin: &str| {
            let store = Mutex::new(Store::open_in_memory().unwrap());
            let pid = store
                .lock()
                .unwrap()
                .upsert_project("o", "r", "/p/o/r")
                .unwrap();
            let fake = FakeSsh::new();
            fake.with_home("/home/u").on(
                Match::script_contains("worktree list --porcelain"),
                Reply::ok(&format!(
                    "{ORIGIN_MARKER}{origin}\nroot {root}\nworktree {root}\nHEAD 1111\nbranch refs/heads/main\n\n"
                )),
            );
            (store, pid, fake)
        };
        async fn run(store: &Mutex<Store>, pid: i64, fake: &FakeSsh) -> HostWorktrees {
            let args = ListHostWorktreesArgs {
                host_alias: "vps".into(),
                project_id: pid,
            };
            list_host_worktrees_with(args, store, fake).await.unwrap()
        }
        let origin_of = |store: &Mutex<Store>, pid: i64| {
            store
                .lock()
                .unwrap()
                .get_project(pid)
                .unwrap()
                .unwrap()
                .github_origin
        };

        let (store, pid, fake) = scan("git@github.com:o/r.git");
        let out = run(&store, pid, &fake).await;
        assert_eq!(out.worktrees.len(), 1, "the origin line is not a worktree");
        let script = fake.calls_for("vps").last().unwrap().script().unwrap();
        assert!(
            script.contains(&format!("git -C '{root}' remote get-url origin")),
            "{script}"
        );
        assert_eq!(
            origin_of(&store, pid).as_deref(),
            Some("git@github.com:o/r.git")
        );

        let (store, pid, fake) = scan("git@github.com:o/r.git");
        store
            .lock()
            .unwrap()
            .set_project_github_origin(pid, Some("git@github.com:x/y.git"))
            .unwrap();
        run(&store, pid, &fake).await;
        assert_eq!(
            origin_of(&store, pid).as_deref(),
            Some("git@github.com:x/y.git")
        );

        let (store, pid, fake) = scan("https://gitlab.com/o/r");
        run(&store, pid, &fake).await;
        assert_eq!(origin_of(&store, pid), None);

        // Review r5-02-3: another repository's checkout at the layout path
        // (a fork's upstream) does not become this project's origin.
        let (store, pid, fake) = scan("git@github.com:upstream/r.git");
        run(&store, pid, &fake).await;
        assert_eq!(origin_of(&store, pid), None);
    }

    /// A login shell can print a banner (a provider MOTD) before the
    /// script's own output; the `root ` line detection scans for it instead
    /// of requiring line 1, so the scan still parses. The porcelain here
    /// lists `feat` before the root entry, so a correctly-identified `main`
    /// row (path == the canonical root) proves the root string extracted
    /// from behind the banner is right — `rows_from_porcelain`'s
    /// first-entry fallback would otherwise wrongly name `feat` as main.
    #[tokio::test]
    async fn list_host_worktrees_tolerates_a_login_banner_before_the_root_line() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let pid = store
            .lock()
            .unwrap()
            .upsert_project("o", "r", "/p/o/r")
            .unwrap();
        let fake = FakeSsh::new();
        let root = "/home/u/projects/github.com/o/r";
        let porcelain = format!(
            "worktree {root}/.claude/worktrees/feat\nHEAD 2222\nbranch refs/heads/feature/feat\n\nworktree {root}\nHEAD 1111\nbranch refs/heads/main\n\n"
        );
        fake.with_home("/home/u").on(
            Match::script_contains("worktree list --porcelain"),
            Reply::ok(&format!("Welcome to vps\nroot {root}\n{porcelain}")),
        );

        let out = list_host_worktrees_with(
            ListHostWorktreesArgs {
                host_alias: "vps".into(),
                project_id: pid,
            },
            &store,
            &fake,
        )
        .await
        .unwrap();

        assert!(out.cloned);
        let names: Vec<&str> = out.worktrees.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["main", "feat"], "main first, then by name");
        let main = out
            .worktrees
            .iter()
            .find(|w| w.name == "main")
            .expect("a main row");
        assert_eq!(main.path, root, "main's path is the canonical root");
    }

    /// A root containing a single quote and a space (an arbitrary
    /// `projects.base_path` setting, not sanitized like owner/repo) still
    /// crosses the ssh argv as one inert word: every occurrence in the
    /// script goes through `shell::quote`, matching its documented escaping.
    #[tokio::test]
    async fn list_host_worktrees_quotes_a_root_containing_a_quote_and_a_space() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let pid = {
            let s = store.lock().unwrap();
            let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
            crate::service::settings::set(
                &s,
                crate::service::settings::PROJECTS_BASE_PATH,
                r#"{"vps":"/mnt/it's fine"}"#,
            )
            .unwrap();
            pid
        };
        let root = "/mnt/it's fine/o/r";
        let fake = FakeSsh::new();
        fake.with_home("/home/u").on(
            Match::script_contains("worktree list --porcelain"),
            Reply::ok(&format!(
                "root {root}\nworktree {root}\nHEAD 1\nbranch refs/heads/main\n\n"
            )),
        );

        let out = list_host_worktrees_with(
            ListHostWorktreesArgs {
                host_alias: "vps".into(),
                project_id: pid,
            },
            &store,
            &fake,
        )
        .await
        .unwrap();
        assert!(out.cloned);

        let script = fake.calls_for("vps").last().unwrap().script().unwrap();
        let q_root = crate::shell::quote(root);
        assert!(
            script.contains(&format!("git -C {q_root} rev-parse --show-toplevel")),
            "{script}"
        );
        assert!(
            script.contains(&format!("\"$top\" -ef {q_root}")),
            "{script}"
        );
        assert!(
            script.contains(&format!("git -C {q_root} worktree list --porcelain")),
            "{script}"
        );
    }

    #[tokio::test]
    async fn list_host_worktrees_reports_not_cloned() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let pid = store
            .lock()
            .unwrap()
            .upsert_project("o", "r", "/p/o/r")
            .unwrap();
        let fake = FakeSsh::new();
        fake.with_home("/home/u").on(
            Match::script_contains("worktree list --porcelain"),
            Reply::ok("__NOT_CLONED__\n"),
        );
        let out = list_host_worktrees_with(
            ListHostWorktreesArgs {
                host_alias: "vps".into(),
                project_id: pid,
            },
            &store,
            &fake,
        )
        .await
        .unwrap();
        assert!(!out.cloned);
        assert!(out.worktrees.is_empty());
    }

    /// Both branches answer an unknown project the same way. `local` used to
    /// read its (empty) worktree list without resolving the project at all,
    /// so a caller that mistyped an id was told "this host has no worktrees"
    /// where a remote host would have said the project does not exist — and
    /// `E_NOTFOUND` is what the tool's own description promises.
    #[tokio::test]
    async fn list_host_worktrees_local_reports_an_unknown_project_as_not_found() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let fake = FakeSsh::new();
        let err = list_host_worktrees_with(
            ListHostWorktreesArgs {
                host_alias: "local".into(),
                project_id: 4242,
            },
            &store,
            &fake,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "E_NOTFOUND");
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn list_host_worktrees_local_uses_the_db_without_ssh() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let pid = {
            let s = store.lock().unwrap();
            let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
            s.upsert_worktree(pid, "main", "/p/o/r", Some("main"))
                .unwrap();
            pid
        };
        let fake = FakeSsh::new();
        let out = list_host_worktrees_with(
            ListHostWorktreesArgs {
                host_alias: "local".into(),
                project_id: pid,
            },
            &store,
            &fake,
        )
        .await
        .unwrap();
        assert!(out.cloned);
        assert_eq!(out.worktrees.len(), 1);
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn list_host_worktrees_git_failure_is_e_git_setup() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let pid = store
            .lock()
            .unwrap()
            .upsert_project("o", "r", "/p/o/r")
            .unwrap();
        let fake = FakeSsh::new();
        fake.with_home("/home/u").on(
            Match::script_contains("worktree list --porcelain"),
            Reply::fail(128, "fatal: not a git repository"),
        );
        let err = list_host_worktrees_with(
            ListHostWorktreesArgs {
                host_alias: "vps".into(),
                project_id: pid,
            },
            &store,
            &fake,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "E_GIT_SETUP");
        assert!(err.message.contains("not a git repository"));
    }
}
