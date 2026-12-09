//! WSL distributions as fleet hosts, on a Windows desktop.
//!
//! A Windows machine has no tmux of its own, but a WSL distribution does: a
//! user with tmux and Claude Code installed in Ubuntu-on-WSL can run fleet
//! sessions on their own machine. Each distribution appears in host discovery
//! as `wsl-<name>` (lower-case, `[a-z0-9._-]`), and a command for that host
//! runs through `wsl.exe --distribution <name> --exec sh -c <command>` instead
//! of `ssh -- <host> <command>`. `ssh` hands the remote login shell the
//! command words joined by spaces; `sh -c` of the same joined string is the
//! same contract, so every script fleet sends works unchanged. No sshd, keys
//! or `~/.ssh/config` entry is needed.
//!
//! What does not carry over: the reverse tunnel (`ssh -R`) that brings a
//! host's Claude Code hooks back to this machine. WSL1 and WSL2 in
//! `networkingMode=mirrored` share `127.0.0.1` with Windows, so the hooks
//! reach the Control API directly; under WSL2's default NAT networking they
//! do not, and sessions run without them (see docs/windows.md).
//!
//! An alias that `~/.ssh/config` also defines stays an SSH host: discovery
//! never shadows a host the user configured.
//!
//! Everywhere but Windows this module finds no distributions and every lookup
//! answers `None`, so nothing else changes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use std::time::{Duration, Instant};

/// Host aliases this module owns start with this.
pub const ALIAS_PREFIX: &str = "wsl-";

/// The distributions found by the last [`refresh`]: `(alias, distribution)`.
static DISTROS: RwLock<Vec<(String, String)>> = RwLock::new(Vec::new());

/// A detection started by [`refresh_in_background`] has not finished yet.
/// Until it does, a `wsl-` alias cannot be told apart from an SSH host, so
/// the callers that route by alias wait for it ([`settled_for`]).
static PENDING: AtomicBool = AtomicBool::new(false);

/// How long a command for a `wsl-` host waits on a detection still running.
/// Past it the command goes ahead with whatever the table holds.
pub const SETTLE_WAIT: Duration = Duration::from_secs(20);

/// Detection has been started on this machine at least once (the Windows
/// desktop's startup does it). Until then a missing `wsl-` alias is never a
/// reason to run `wsl.exe`: on every other platform nothing is detected.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// The `~/.ssh/config` aliases the last detection left out: a miss on one of
/// them is an SSH host, not a distribution to look for again.
static TAKEN: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Whether the last detection that answered found any distribution
/// (w78-7). `true` until one answers, so nothing is skipped on a guess;
/// kept apart from [`DISTROS`], which leaves out aliases `~/.ssh/config`
/// takes.
static ANY_DISTRO: AtomicBool = AtomicBool::new(true);

/// `wsl.exe --list --running`'s last answer and when (w78-7): every
/// terminal attach asks, and a cold WSL service takes seconds to say.
static RUNNING: std::sync::Mutex<Option<(Instant, Listing)>> = std::sync::Mutex::new(None);

/// How long [`RUNNING`]'s answer stands, `NoAnswer` included.
const RUNNING_TTL: Duration = Duration::from_secs(10);

/// PURE: whether a distribution exists after `listing`, given what was
/// known before (`prev`) and whether the table was empty.
fn any_distro_after(prev: bool, listing: &Listing, table_was_empty: bool) -> bool {
    match listing {
        Listing::Found(found) => !found.is_empty(),
        Listing::NonZero if table_was_empty => false,
        Listing::NonZero | Listing::NoAnswer => prev,
    }
}

/// When the last detection ended, and whether `wsl.exe` answered.
static LAST_DETECTION: std::sync::Mutex<Option<(Instant, bool)>> = std::sync::Mutex::new(None);

/// After a detection that answered, a `wsl-` alias missing from the table
/// runs another one at most this often: a distribution installed since, or
/// one renamed, is found without a restart, and a host that is simply gone
/// does not spawn `wsl.exe` on every tick.
pub const REDETECT_EVERY: Duration = Duration::from_secs(60);

/// After a detection that did not answer (a WSL service still starting when
/// the app did), the next miss may try again after this long. Without it a
/// slow first `wsl.exe` would send every `wsl-` alias to `ssh` for the rest
/// of the session.
pub const REDETECT_AFTER_FAILURE: Duration = Duration::from_secs(10);

/// The deadline of a re-detection (the startup one is the caller's).
const REDETECT_TIMEOUT: Duration = Duration::from_secs(15);

/// The fleet alias for a distribution name: `wsl-` plus the name
/// lower-cased, every character outside `[a-z0-9._-]` turned into `-`.
/// `None` when nothing usable is left.
pub fn alias_for(distro: &str) -> Option<String> {
    let slug: String = distro
        .trim()
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        return None;
    }
    let alias = format!("{ALIAS_PREFIX}{slug}");
    crate::validate::host_alias_syntax(&alias).ok()?;
    Some(alias)
}

/// Parse `wsl.exe --list --quiet`: one distribution per line. wsl.exe writes
/// UTF-16LE (with or without a BOM) unless `WSL_UTF8=1`, so both are read.
/// Docker Desktop's internal distributions are not hosts anyone runs
/// sessions on and are left out.
pub fn parse_list(raw: &[u8]) -> Vec<String> {
    // UTF-8 text never holds a NUL; UTF-16LE of anything but CJK does, in
    // every other byte. A non-ASCII name breaks the strict every-odd-byte
    // test, so any NUL at all decides it.
    let looks_utf16 = raw.starts_with(&[0xFF, 0xFE]) || raw.contains(&0);
    let text = if looks_utf16 {
        let units: Vec<u16> = (0..raw.len() / 2)
            .map(|i| u16::from_le_bytes([raw[2 * i], raw[2 * i + 1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(|l| l.trim().trim_matches('\0').trim())
        .filter(|l| !l.is_empty())
        .filter(|l| !l.to_ascii_lowercase().starts_with("docker-desktop"))
        .map(str::to_string)
        .collect()
}

/// Pair each distribution with its alias, leaving out any alias `taken` (an
/// `~/.ssh/config` host) and any name that yields no alias or a duplicate.
pub fn assign_aliases(distros: &[String], taken: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for d in distros {
        let Some(alias) = alias_for(d) else { continue };
        if taken.contains(&alias) || out.iter().any(|(a, _)| *a == alias) {
            continue;
        }
        out.push((alias, d.clone()));
    }
    out
}

/// The distribution behind `alias`, when it is one [`refresh`] found.
pub fn distro_for(alias: &str) -> Option<String> {
    if !alias.starts_with(ALIAS_PREFIX) {
        return None;
    }
    DISTROS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(a, _)| a == alias)
        .map(|(_, d)| d.clone())
}

/// Whether `alias` is a WSL host (see [`distro_for`]).
pub fn is_wsl_host(alias: &str) -> bool {
    distro_for(alias).is_some()
}

/// The WSL hosts [`refresh`] last found, as `(alias, distribution)`.
pub fn hosts() -> Vec<(String, String)> {
    DISTROS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// What one `wsl.exe --list --quiet` said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    /// It exited 0 with these distributions (possibly none).
    Found(Vec<String>),
    /// It exited non-zero. WSL with no distribution does that, and so does a
    /// WSL service that failed for a moment: the two cannot be told apart.
    NonZero,
    /// It could not be run, or overran its deadline and was killed.
    NoAnswer,
}

/// The table after a detection, and whether that detection counts as an
/// answer (for the re-detection rate, [`refresh_due`]), from the table
/// before it (`prev`) and what `wsl.exe` said. Pure, so every case is
/// tested without a `wsl.exe`:
///
/// - `Found` replaces the table (aliases in `taken` stay SSH hosts);
/// - `NonZero` over a table with hosts keeps them and is not an answer, so
///   the next try comes after [`REDETECT_AFTER_FAILURE`]: a transient failure
///   must not drop hosts in use. Over an empty table it is "WSL has no
///   distribution", an answer;
/// - `NoAnswer` keeps the table and is not an answer.
pub fn apply_detection(
    prev: &[(String, String)],
    listing: Listing,
    taken: &[String],
) -> (Vec<(String, String)>, bool) {
    match listing {
        Listing::Found(found) => (assign_aliases(&found, taken), true),
        Listing::NonZero if prev.is_empty() => (Vec::new(), true),
        Listing::NonZero | Listing::NoAnswer => (prev.to_vec(), false),
    }
}

/// Re-detect the distributions (blocking, bounded by `timeout`) and replace
/// the table. Aliases in `taken` stay SSH hosts. A failed or timed-out
/// `wsl.exe` keeps the previous table rather than dropping hosts in use
/// (see [`apply_detection`]).
pub fn refresh(taken: &[String], timeout: Duration) {
    *TAKEN
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = taken.to_vec();
    let listing = detect(timeout);
    let answer = listing.clone();
    let prev = hosts();
    ANY_DISTRO.store(
        any_distro_after(
            ANY_DISTRO.load(Ordering::Acquire),
            &listing,
            prev.is_empty(),
        ),
        Ordering::Release,
    );
    let (table, answered) = apply_detection(&prev, listing, taken);
    *LAST_DETECTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((Instant::now(), answered));
    match answer {
        Listing::NoAnswer => tracing::warn!(
            timeout_ms = timeout.as_millis() as u64,
            "[wsl] wsl.exe --list did not answer; keeping the previous host table"
        ),
        Listing::NonZero if !answered => {
            tracing::warn!("[wsl] wsl.exe --list failed; keeping the previous host table")
        }
        _ => tracing::info!(hosts = ?table, "[wsl] distributions found"),
    }
    *DISTROS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = table;
}

/// [`refresh`] on a thread of its own, so a WSL service that takes seconds
/// to start (the first `wsl.exe` after a boot does) never holds up the app's
/// startup. Until it finishes, [`settled_for`] holds back commands for
/// `wsl-` aliases, which could otherwise go to `ssh` as an unknown host.
///
/// `taken` is called on that thread too: reading `~/.ssh/config` (and what it
/// `Include`s) can itself stall on a redirected profile that is offline.
pub fn refresh_in_background(
    taken: impl FnOnce() -> Vec<String> + Send + 'static,
    timeout: Duration,
) {
    ENABLED.store(true, Ordering::Release);
    PENDING.store(true, Ordering::Release);
    std::thread::spawn(move || {
        refresh(&taken(), timeout);
        PENDING.store(false, Ordering::Release);
    });
}

/// Whether a background detection is still running.
pub fn pending() -> bool {
    PENDING.load(Ordering::Acquire)
}

/// Whether another detection is due at all: not while one is running, and
/// not sooner than [`REDETECT_EVERY`] after a detection that answered
/// ([`REDETECT_AFTER_FAILURE`] after one that did not). `last` is when the
/// previous detection ended and whether it answered; `None` is never, and
/// then one is due.
pub fn refresh_due(pending: bool, last: Option<(Instant, bool)>, now: Instant) -> bool {
    if pending {
        return false;
    }
    match last {
        None => true,
        Some((at, answered)) => {
            let every = if answered {
                REDETECT_EVERY
            } else {
                REDETECT_AFTER_FAILURE
            };
            now.saturating_duration_since(at) >= every
        }
    }
}

/// Whether a `wsl-` alias the table does not hold should start another
/// detection: not for a known host or an `~/.ssh/config` alias, and
/// otherwise when [`refresh_due`] says so.
pub fn redetect_due(
    alias: &str,
    known: bool,
    taken: &[String],
    pending: bool,
    last: Option<(Instant, bool)>,
    now: Instant,
) -> bool {
    if !alias.starts_with(ALIAS_PREFIX) || known || taken.iter().any(|t| t == alias) {
        return false;
    }
    refresh_due(pending, last, now)
}

/// Start a background detection when `alias` is a `wsl-` alias the table
/// does not hold and [`redetect_due`] says one is due. Only once detection
/// is in use on this machine ([`refresh_in_background`] ran).
fn redetect_if_missing(alias: &str) {
    if !alias.starts_with(ALIAS_PREFIX) {
        return;
    }
    start_detection_if(|last| {
        redetect_due(
            alias,
            distro_for(alias).is_some(),
            &TAKEN
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            pending(),
            last,
            Instant::now(),
        )
    });
}

/// Start a background detection when `due` (given the last detection) says
/// so. Only once detection is in use on this machine
/// ([`refresh_in_background`] ran): on every other platform nothing is
/// detected.
fn start_detection_if(due: impl FnOnce(Option<(Instant, bool)>) -> bool) {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    // Held across the decision and the start, so two callers missing at once
    // start one detection, not two.
    let last = LAST_DETECTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !due(*last) {
        return;
    }
    tracing::info!("[wsl] detecting the distributions again");
    // Marked pending before the lock is released: the next caller sees it.
    PENDING.store(true, Ordering::Release);
    drop(last);
    std::thread::spawn(|| {
        let taken: Vec<String> = crate::ssh_config::load_user_config()
            .into_iter()
            .map(|h| h.alias)
            .collect();
        refresh(&taken, REDETECT_TIMEOUT);
        PENDING.store(false, Ordering::Release);
    });
}

/// Whether a command for `alias` must wait for a running detection: only a
/// `wsl-` alias the table does not hold yet (a known host goes ahead at
/// once, whatever else is being detected). Such an alias first starts
/// another detection when one is due ([`redetect_due`]).
fn needs_wait(alias: &str) -> bool {
    if !alias.starts_with(ALIAS_PREFIX) || distro_for(alias).is_some() {
        return false;
    }
    redetect_if_missing(alias);
    true
}

/// Wait, at most [`SETTLE_WAIT`], for a running detection when `alias` could
/// be one of its hosts ([`needs_wait`]); return at once for any other alias,
/// or when nothing is running.
pub async fn settled_for(alias: &str) {
    if needs_wait(alias) {
        wait_settled().await;
    }
}

/// [`settled_for`] for a caller on a plain thread, off the async runtime.
/// Never on a runtime worker: it sleeps there for up to [`SETTLE_WAIT`]
/// (`pty_open` awaits [`settled_for`] instead, review w12-2).
pub fn settled_for_blocking(alias: &str) {
    if !needs_wait(alias) {
        return;
    }
    let deadline = Instant::now() + SETTLE_WAIT;
    while pending() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Wait, at most [`SETTLE_WAIT`], for a running detection to end.
async fn wait_settled() {
    let deadline = Instant::now() + SETTLE_WAIT;
    while pending() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Bring the table up to date for a host picker (Add host): run one more
/// detection when [`refresh_due`] says one is due, and wait (at most
/// [`SETTLE_WAIT`]) for it or for one already running. A distribution
/// installed since the last detection is then listed without a restart.
/// A no-op where detection is not in use (every platform but Windows).
pub async fn refresh_if_due() {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    start_detection_if(|last| refresh_due(pending(), last, Instant::now()));
    wait_settled().await;
}

/// `wsl.exe`: `%SystemRoot%\System32\wsl.exe` when it is there, else the
/// name for a PATH lookup.
pub fn wsl_binary() -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .map(|r| std::path::PathBuf::from(r).join("System32").join("wsl.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("wsl.exe"))
}

/// Run `wsl.exe --list --quiet` with a deadline. `NoAnswer` when it could
/// not be run or overran (a WSL service still starting can take seconds),
/// and then the process is killed rather than left behind; `NonZero` when it
/// failed, which is also what WSL with no distribution does.
#[cfg(windows)]
fn detect(timeout: Duration) -> Listing {
    let mut cmd = crate::proc::std_command(wsl_binary());
    cmd.args(["--list", "--quiet"]);
    list_with_deadline(cmd, timeout)
}

#[cfg(not(windows))]
fn detect(_timeout: Duration) -> Listing {
    Listing::NoAnswer
}

/// Run a `--list`-shaped command with a deadline and parse what it printed.
#[cfg_attr(not(windows), allow(dead_code))]
fn list_with_deadline(cmd: std::process::Command, timeout: Duration) -> Listing {
    match run_with_deadline(cmd, timeout) {
        None => Listing::NoAnswer,
        Some((false, _)) => Listing::NonZero,
        Some((true, out)) => Listing::Found(parse_list(&out)),
    }
}

/// Run `cmd` with a deadline: whether it exited 0, and its stdout. `None`
/// when it could not be run or overran (then it is killed, not left behind).
/// stdout is read on its own thread so a full pipe never stalls the child.
#[cfg_attr(not(windows), allow(dead_code))]
fn run_with_deadline(mut cmd: std::process::Command, timeout: Duration) -> Option<(bool, Vec<u8>)> {
    use std::io::Read;
    let Ok(mut child) = cmd
        .env("WSL_UTF8", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return None;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    Some((status.success(), out))
}

/// Separates the identity file from tmux's answer in [`hosting_probe_script`]'s
/// output.
const PROBE_MARK: &str = "__fleet_wsl_hosting__";

/// The script [`distro_hosting`] runs in a distribution: print the
/// fleet-agent's identity file (when there is one), then whether this
/// distribution's tmux has `session_name`, exactly.
pub fn hosting_probe_script(session_name: &str) -> String {
    format!(
        "cat \"$HOME\"/{path} 2>/dev/null; printf '\\n{PROBE_MARK}'; \
         if tmux has-session -t {target} 2>/dev/null; then printf yes; else printf no; fi",
        path = fleet_proto::identity::RELATIVE_PATH,
        target = crate::shell::quote(&crate::tmux::exact_session(session_name)),
    )
}

/// What [`hosting_probe_script`] printed: the alias the distribution's
/// fleet-agent says it is (`None` without a readable identity file), and
/// whether its tmux has the session.
pub fn read_hosting_probe(out: &str) -> (Option<String>, bool) {
    let Some((id, has)) = out.rsplit_once(PROBE_MARK) else {
        return (None, false);
    };
    (
        fleet_proto::identity::parse(id).map(|id| id.host_alias),
        has.trim() == "yes",
    )
}

/// How long [`distro_hosting`] trusts what a distribution's identity file
/// said, so attaching to some other host does not ask every distribution
/// again each time.
const IDENTITY_TTL: Duration = Duration::from_secs(60);

/// Each running distribution's agent alias as last read: `(distribution,
/// when, alias)`.
static IDENTITIES: std::sync::Mutex<Vec<(String, Instant, Option<String>)>> =
    std::sync::Mutex::new(Vec::new());

/// Whether a distribution must be asked about `alias`: not when what it said
/// within [`IDENTITY_TTL`] names another alias (or none).
pub fn must_ask(cached: Option<(Instant, Option<&str>)>, alias: &str, now: Instant) -> bool {
    match cached {
        Some((at, said)) if now.saturating_duration_since(at) < IDENTITY_TTL => said == Some(alias),
        _ => true,
    }
}

/// The running WSL distribution on THIS machine that is the fleet host
/// `alias` and holds `session_name`: its fleet-agent's identity file names
/// that alias and its tmux has the session. Blocking; never under a lock.
///
/// The case it exists for is a Windows desktop on a machine whose agent runs
/// in WSL: the desktop's own home has no identity file (the agent's is in
/// the distribution), so the attach went to `ssh <alias>`, which from the
/// machine itself is a host key it never recorded, a login it may not have,
/// or Windows' own sshd. Only RUNNING distributions are asked, so a stopped
/// one is never booted, and only on Windows once detection is in use.
pub fn distro_hosting(alias: &str, session_name: &str) -> Option<String> {
    if !ENABLED.load(Ordering::Acquire)
        || !ANY_DISTRO.load(Ordering::Acquire)
        || alias == "local"
        || alias.starts_with(ALIAS_PREFIX)
    {
        return None;
    }
    let Listing::Found(running) = running_cached() else {
        return None;
    };
    for distro in running {
        let cached = {
            let ids = IDENTITIES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ids.iter()
                .find(|(d, _, _)| *d == distro)
                .map(|(_, at, said)| (*at, said.clone()))
        };
        if !must_ask(
            cached.as_ref().map(|(at, said)| (*at, said.as_deref())),
            alias,
            Instant::now(),
        ) {
            continue;
        }
        let mut cmd = crate::proc::std_command(wsl_binary());
        cmd.args(exec_args(&distro, &[&hosting_probe_script(session_name)]));
        let Some((_, out)) = run_with_deadline(cmd, Duration::from_secs(5)) else {
            continue;
        };
        let (said, has) = read_hosting_probe(&String::from_utf8_lossy(&out));
        let hit = said.as_deref() == Some(alias) && has;
        {
            let mut ids = IDENTITIES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ids.retain(|(d, _, _)| *d != distro);
            ids.push((distro.clone(), Instant::now(), said));
        }
        if hit {
            tracing::info!(
                alias,
                distro,
                "[wsl] the host is this machine's own distribution; attaching through wsl.exe"
            );
            return Some(distro);
        }
    }
    None
}

/// [`list_running`], answered from [`RUNNING`] within [`RUNNING_TTL`].
fn running_cached() -> Listing {
    let now = Instant::now();
    {
        let cached = RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, l)) = cached.as_ref() {
            if now.saturating_duration_since(*at) < RUNNING_TTL {
                return l.clone();
            }
        }
    }
    let l = list_running(Duration::from_secs(3));
    *RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((Instant::now(), l.clone()));
    l
}

/// `wsl.exe --list --running --quiet` with a deadline.
#[cfg(windows)]
fn list_running(timeout: Duration) -> Listing {
    let mut cmd = crate::proc::std_command(wsl_binary());
    cmd.args(["--list", "--running", "--quiet"]);
    list_with_deadline(cmd, timeout)
}

#[cfg(not(windows))]
fn list_running(_timeout: Duration) -> Listing {
    Listing::NoAnswer
}

/// The `wsl.exe` arguments that run `args` in `distro` the way `ssh` would
/// run them on a host: the words joined by spaces, read by a shell.
///
/// `--cd ~` starts it in the Linux user's home, where `ssh` would: without
/// it wsl.exe keeps the Windows working directory (`/mnt/c/...`), and every
/// relative path fleet sends would resolve there.
pub fn exec_args(distro: &str, args: &[&str]) -> Vec<String> {
    vec![
        "--distribution".into(),
        distro.into(),
        "--cd".into(),
        "~".into(),
        "--exec".into(),
        "sh".into(),
        "-c".into(),
        args.join(" "),
    ]
}

/// A `tokio` command running `args` in `distro` (see [`exec_args`]).
/// `WSL_UTF8=1` makes wsl.exe's own messages (a distribution that no longer
/// exists, a WSL service that failed) UTF-8 instead of UTF-16, so they read
/// as text in an error rather than as NUL-riddled bytes.
pub fn command(distro: &str, args: &[&str]) -> tokio::process::Command {
    let mut cmd = crate::proc::command(wsl_binary());
    cmd.args(exec_args(distro, args));
    cmd.env("WSL_UTF8", "1");
    cmd.stdin(std::process::Stdio::null());
    cmd
}

/// The interactive attach for a WSL host: `wsl.exe` running `bash -lc` with
/// the attach script, the same script `ssh -tt` carries to a remote host.
pub fn attach_argv(distro: &str, script: &str) -> Vec<String> {
    vec![
        wsl_binary().to_string_lossy().into_owned(),
        "--distribution".into(),
        distro.into(),
        "--cd".into(),
        "~".into(),
        "--exec".into(),
        "bash".into(),
        "-lc".into(),
        script.into(),
    ]
}

/// Held by every test that swaps the process-wide table, so two of them
/// never see each other's hosts.
#[cfg(test)]
pub(crate) static TEST_TABLE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Replace the table directly, for tests elsewhere in the crate (hold
/// [`TEST_TABLE_LOCK`]).
#[cfg(test)]
pub(crate) fn set_for_tests(table: Vec<(String, String)>) {
    *DISTROS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = table;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le(s: &str, bom: bool) -> Vec<u8> {
        let mut out = if bom { vec![0xFF, 0xFE] } else { Vec::new() };
        for u in s.encode_utf16() {
            out.extend(u.to_le_bytes());
        }
        out
    }

    #[test]
    fn the_list_is_read_as_utf16_with_or_without_a_bom_and_as_utf8() {
        let listing = "Ubuntu-22.04\r\nDebian\r\ndocker-desktop\r\ndocker-desktop-data\r\n\r\n";
        let want = vec!["Ubuntu-22.04".to_string(), "Debian".to_string()];
        assert_eq!(parse_list(&utf16le(listing, true)), want);
        assert_eq!(parse_list(&utf16le(listing, false)), want);
        assert_eq!(parse_list(listing.as_bytes()), want);
        assert!(parse_list(b"").is_empty());
    }

    #[test]
    fn a_non_ascii_name_in_utf16_without_a_bom_is_still_utf16() {
        let listing = "Übuntu\r\nDebian\r\n";
        assert_eq!(
            parse_list(&utf16le(listing, false)),
            vec!["Übuntu".to_string(), "Debian".to_string()]
        );
    }

    /// The deadline kills an overrunning `wsl.exe` instead of leaving it
    /// behind; a non-zero exit is its own answer, `NonZero`, which
    /// [`apply_detection`] reads against the table it had.
    #[cfg(unix)]
    #[test]
    fn listing_has_a_deadline_and_tells_a_failure_from_no_answer() {
        let run = |script: &str, ms: u64| {
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", script]);
            list_with_deadline(cmd, Duration::from_millis(ms))
        };
        assert_eq!(
            run("printf 'Ubuntu\\nDebian\\n'", 5_000),
            Listing::Found(vec!["Ubuntu".to_string(), "Debian".to_string()])
        );
        assert_eq!(run("printf ''", 5_000), Listing::Found(vec![]));
        assert_eq!(
            run("echo 'no distributions'; exit 1", 5_000),
            Listing::NonZero
        );
        let started = Instant::now();
        assert_eq!(run("sleep 30", 200), Listing::NoAnswer);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "killed, not waited out"
        );
    }

    /// w78-7: a machine whose WSL answered "no distribution" skips the
    /// per-attach probe; a failed or missing answer keeps what was known.
    #[test]
    fn a_wsl_without_distributions_is_remembered() {
        assert!(!any_distro_after(true, &Listing::Found(vec![]), false));
        assert!(any_distro_after(
            false,
            &Listing::Found(vec!["U".into()]),
            true
        ));
        assert!(!any_distro_after(true, &Listing::NonZero, true));
        assert!(any_distro_after(true, &Listing::NonZero, false));
        assert!(any_distro_after(true, &Listing::NoAnswer, true));
        assert!(!any_distro_after(false, &Listing::NoAnswer, false));
    }

    #[test]
    fn only_a_wsl_alias_waits_on_a_running_detection() {
        let _table = TEST_TABLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        PENDING.store(true, Ordering::Release);
        let started = Instant::now();
        settled_for_blocking("mefistos");
        // "At once" against a SETTLE_WAIT (20 s) hang, not a scheduler's
        // 100 ms (w68-6).
        assert!(started.elapsed() < Duration::from_secs(1));
        let waiter = std::thread::spawn(|| {
            let started = Instant::now();
            settled_for_blocking("wsl-ubuntu");
            started.elapsed()
        });
        std::thread::sleep(Duration::from_millis(150));
        // Still waiting: the waiting itself, not a duration the thread
        // measured from whenever it got scheduled.
        assert!(!waiter.is_finished(), "a WSL alias waits on the detection");
        PENDING.store(false, Ordering::Release);
        let waited = waiter.join().unwrap();
        assert!(waited < SETTLE_WAIT, "{waited:?}");
    }

    /// A transient failure of `wsl.exe --list` never empties a table in use:
    /// it keeps the hosts and counts as unanswered (a retry after 10 s, not
    /// a minute). Over an empty table it is "no distribution", an answer.
    #[test]
    fn a_failed_listing_keeps_the_hosts_in_use() {
        let prev = vec![("wsl-ubuntu".to_string(), "Ubuntu".to_string())];
        assert_eq!(
            apply_detection(&prev, Listing::NonZero, &[]),
            (prev.clone(), false)
        );
        assert_eq!(apply_detection(&[], Listing::NonZero, &[]), (vec![], true));
        assert_eq!(
            apply_detection(&prev, Listing::NoAnswer, &[]),
            (prev.clone(), false)
        );
        assert_eq!(
            apply_detection(&[], Listing::NoAnswer, &[]),
            (vec![], false)
        );
        assert_eq!(
            apply_detection(&prev, Listing::Found(vec!["Debian".into()]), &[]),
            (vec![("wsl-debian".to_string(), "Debian".to_string())], true)
        );
        assert_eq!(
            apply_detection(&prev, Listing::Found(vec![]), &[]),
            (vec![], true),
            "a clean empty listing is an answer: the distribution is gone"
        );
        assert_eq!(
            apply_detection(
                &[],
                Listing::Found(vec!["Debian".into()]),
                &["wsl-debian".into()]
            ),
            (vec![], true),
            "an ~/.ssh/config alias stays an SSH host"
        );
    }

    /// A known WSL host never waits on a detection some other alias started;
    /// an alias the table does not hold still does.
    #[test]
    fn a_known_wsl_host_does_not_wait_on_a_running_detection() {
        let _table = TEST_TABLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_for_tests(vec![("wsl-a".into(), "A".into())]);
        PENDING.store(true, Ordering::Release);

        let started = Instant::now();
        settled_for_blocking("wsl-a");
        assert!(started.elapsed() < Duration::from_secs(1));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let started = Instant::now();
        rt.block_on(settled_for("wsl-a"));
        assert!(started.elapsed() < Duration::from_secs(1));

        let waiter = std::thread::spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            let started = Instant::now();
            rt.block_on(settled_for("wsl-b"));
            started.elapsed()
        });
        std::thread::sleep(Duration::from_millis(150));
        let still_waiting = !waiter.is_finished();
        PENDING.store(false, Ordering::Release);
        let waited = waiter.join().unwrap();
        set_for_tests(Vec::new());
        assert!(still_waiting, "an alias the table lacks waits (w68-6)");
        assert!(waited < SETTLE_WAIT, "{waited:?}");
    }

    /// Add host's re-detection: due when there never was one, not while one
    /// runs, not right after one, and again once the last is stale.
    #[test]
    fn a_host_picker_redetects_only_when_due() {
        let now = Instant::now() + Duration::from_secs(3600);
        let ago = |s: u64| now - Duration::from_secs(s);
        assert!(refresh_due(false, None, now), "never detected");
        assert!(!refresh_due(true, None, now), "one is running");
        assert!(!refresh_due(false, Some((ago(5), true)), now), "fresh");
        assert!(refresh_due(false, Some((ago(61), true)), now), "stale");
        assert!(!refresh_due(false, Some((ago(5), false)), now));
        assert!(
            refresh_due(false, Some((ago(11), false)), now),
            "failed, retried"
        );
    }

    /// A slow first `wsl.exe` must not pin `wsl-` aliases to `ssh` for the
    /// session: a miss after a failed detection tries again soon, after one
    /// that answered only once a minute, and never for an SSH alias, another
    /// alias, a known host or while a detection runs.
    #[test]
    fn a_missing_wsl_alias_redetects_rate_limited() {
        let now = Instant::now() + Duration::from_secs(3600);
        let ago = |s: u64| now - Duration::from_secs(s);
        let due = |alias, known, pending, last| redetect_due(alias, known, &[], pending, last, now);
        assert!(due("wsl-ubuntu", false, false, None));
        assert!(due("wsl-ubuntu", false, false, Some((ago(11), false))));
        assert!(!due("wsl-ubuntu", false, false, Some((ago(5), false))));
        assert!(!due("wsl-ubuntu", false, false, Some((ago(30), true))));
        assert!(due("wsl-ubuntu", false, false, Some((ago(61), true))));
        assert!(!due("wsl-ubuntu", true, false, None), "known");
        assert!(!due("wsl-ubuntu", false, true, None), "already running");
        assert!(!due("mefistos", false, false, None), "not a wsl- alias");
        assert!(
            !redetect_due("wsl-box", false, &["wsl-box".into()], false, None, now),
            "an ~/.ssh/config alias stays an SSH host"
        );
    }

    #[test]
    fn aliases_are_lower_case_slugs_under_the_prefix() {
        assert_eq!(
            alias_for("Ubuntu-22.04").as_deref(),
            Some("wsl-ubuntu-22.04")
        );
        assert_eq!(
            alias_for("My Distro (dev)").as_deref(),
            Some("wsl-my-distro--dev")
        );
        assert_eq!(alias_for("  Arch  ").as_deref(), Some("wsl-arch"));
        assert_eq!(alias_for("***"), None);
        assert_eq!(alias_for(""), None);
        // Whatever comes out is a valid host alias.
        let a = alias_for("Ünïcode Dìstro").unwrap();
        assert!(crate::validate::host_alias_syntax(&a).is_ok(), "{a}");
    }

    #[test]
    fn an_ssh_config_alias_and_a_duplicate_slug_stay_out() {
        let distros = vec![
            "Ubuntu".to_string(),
            "ubuntu".to_string(),
            "Debian".to_string(),
        ];
        let table = assign_aliases(&distros, &["wsl-debian".to_string()]);
        assert_eq!(
            table,
            vec![("wsl-ubuntu".to_string(), "Ubuntu".to_string())]
        );
    }

    #[test]
    fn a_command_runs_the_joined_words_under_sh_like_ssh_would() {
        assert_eq!(
            exec_args("Ubuntu", &["bash", "-lc", "'tmux ls'"]),
            vec![
                "--distribution",
                "Ubuntu",
                "--cd",
                "~",
                "--exec",
                "sh",
                "-c",
                "bash -lc 'tmux ls'"
            ]
        );
        let argv = attach_argv("Ubuntu", "exec tmux attach");
        assert!(argv[0].ends_with("wsl.exe"), "{argv:?}");
        assert_eq!(
            argv[1..],
            [
                "--distribution",
                "Ubuntu",
                "--cd",
                "~",
                "--exec",
                "bash",
                "-lc",
                "exec tmux attach"
            ]
        );
    }

    #[test]
    fn lookups_answer_only_for_found_distributions() {
        let _table = TEST_TABLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_for_tests(vec![("wsl-ubuntu".into(), "Ubuntu".into())]);
        assert_eq!(distro_for("wsl-ubuntu").as_deref(), Some("Ubuntu"));
        assert!(is_wsl_host("wsl-ubuntu"));
        assert!(!is_wsl_host("wsl-debian"));
        assert!(!is_wsl_host("mefistos"));
        set_for_tests(Vec::new());
        assert!(!is_wsl_host("wsl-ubuntu"));
    }

    /// The probe's output names the distribution's agent alias and whether
    /// its tmux has the session; anything else reads as "not this host".
    #[test]
    fn the_hosting_probe_reads_the_agent_alias_and_the_session() {
        let id = r#"{"host_alias":"apollo","hub":"wss://hub/agent"}"#;
        assert_eq!(
            read_hosting_probe(&format!("{id}\n\n{PROBE_MARK}yes")),
            (Some("apollo".into()), true)
        );
        assert_eq!(
            read_hosting_probe(&format!("{id}\n{PROBE_MARK}no")),
            (Some("apollo".into()), false)
        );
        // No identity file: the session alone never makes it this host.
        assert_eq!(
            read_hosting_probe(&format!("\n{PROBE_MARK}yes")),
            (None, true)
        );
        assert_eq!(read_hosting_probe("garbage"), (None, false));
        assert_eq!(
            read_hosting_probe(&format!(r#"{{"host_alias":"-x"}}{PROBE_MARK}yes"#)),
            (None, true),
            "an alias the identity file may not carry"
        );
    }

    /// The script really runs under `sh`: it prints the identity file under
    /// `$HOME` and asks tmux (here a socket directory with no server) about
    /// the session, quoting a hostile session name as one inert argument.
    #[cfg(unix)]
    #[test]
    fn the_hosting_probe_script_runs_under_sh() {
        let home = tempfile::tempdir().unwrap();
        let id = r#"{"host_alias":"apollo","hub":""}"#;
        let file = fleet_proto::identity::path(home.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, id).unwrap();
        let tmux_dir = tempfile::tempdir().unwrap();
        let canary = home.path().join("pwned");
        let name = format!("s'; touch {} #", canary.display());
        let out = std::process::Command::new("sh")
            .args(["-c", &hosting_probe_script(&name)])
            .env("HOME", home.path())
            .env("TMUX_TMPDIR", tmux_dir.path())
            .env_remove("TMUX")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            read_hosting_probe(&out),
            (Some("apollo".into()), false),
            "{out}"
        );
        assert!(!canary.exists(), "the session name ran as a command");
    }

    /// A distribution whose agent said, within the TTL, that it is another
    /// host is not asked again; one it never answered for, or long ago, is.
    #[test]
    fn a_distribution_is_asked_again_only_when_it_may_be_the_host() {
        let now = Instant::now();
        assert!(must_ask(None, "apollo", now));
        assert!(must_ask(Some((now, Some("apollo"))), "apollo", now));
        assert!(!must_ask(Some((now, Some("mac"))), "apollo", now));
        assert!(!must_ask(Some((now, None)), "apollo", now));
        let stale = now - IDENTITY_TTL - Duration::from_secs(1);
        assert!(must_ask(Some((stale, Some("mac"))), "apollo", now));
    }

    /// Off Windows (detection never enabled) nothing is asked.
    #[test]
    fn no_distribution_hosts_anything_where_detection_is_off() {
        if !ENABLED.load(Ordering::Acquire) {
            assert_eq!(distro_hosting("apollo", "s"), None);
        }
        assert_eq!(distro_hosting("local", "s"), None);
        assert_eq!(distro_hosting("wsl-ubuntu", "s"), None);
    }
}
