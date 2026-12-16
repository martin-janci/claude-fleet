//! ControlMaster-backed SSH client.
//!
//! Why ControlMaster: every list_sessions / kill / rename involves a tmux
//! command on the remote host. Without a persistent socket each call pays
//! the full ssh handshake (~500-2000ms on a LAN, more over WAN). With
//! ControlMaster the first call sets up the master, every subsequent call
//! multiplexes through it and returns in <50ms.
//!
//! Socket path: ~/.cache/claude-fleet/cm-<host>.sock — dedicated to this app
//! so we never collide with a user's global ssh ControlPath setting.
//!
//! ## Master lifecycle
//!
//! Every `run` passes `-o ControlMaster=auto -o ControlPath=... -o
//! ControlPersist=10m`, so ssh itself owns the master: the first connection
//! to a host establishes it, subsequent ones multiplex, and after 10 min
//! idle it self-closes — the next call simply re-establishes it. There is no
//! app-side "is the master spawned" cache to go stale (the previous design
//! cached that in a `OnceCell` and silently lost multiplexing once the master
//! self-closed). Concurrent first-connects are serialised by ssh via the
//! ControlPath.

use crate::ipc_error::{codes, IpcError};
use dashmap::DashMap;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Floor for the wall-clock bound derived from a connect timeout (see
/// `SshClient::default_wall_clock`).
const DEFAULT_WALL_CLOCK_FLOOR: Duration = Duration::from_secs(30);
/// Wall-clock bound for `upload_file`: a large file over a slow link needs
/// far more than a probe, but it still must not hang forever.
pub(crate) const UPLOAD_WALL_CLOCK: Duration = Duration::from_secs(300);
/// Bound on each of the two best-effort control requests issued after a
/// wall-clock timeout (`ssh -O check`, then `ssh -O exit` if needed). A
/// timed-out call can therefore take up to `wall_clock + 2 × this` before it
/// returns.
const MASTER_RESET_TIMEOUT: Duration = Duration::from_secs(5);

struct SshClientInner {
    /// Hosts a command has been run against — used only so `shutdown_all`
    /// knows which ControlPaths to close on app exit.
    seen: DashMap<String, ()>,
    /// Per-host `$HOME` cache. A host's home directory does not change for
    /// the lifetime of the app, so the `printenv HOME` round-trip is paid
    /// once and reused (it was previously one SSH round-trip per new_session).
    homes: DashMap<String, String>,
    /// Per-host count of `run_child` calls currently live. A wall-clock
    /// timeout must not reset the shared ControlMaster while other commands
    /// (an upload, another probe) are still multiplexed through it.
    in_flight: DashMap<String, usize>,
    /// Per-host count of masters actually reset after a timeout since
    /// launch. Reported in the diagnostics bundle; tests use it to prove the
    /// reset is skipped when it would collateral-damage.
    master_resets: DashMap<String, usize>,
    /// Per-host transport resolver, or `None` for a client that is SSH-only.
    /// See [`crate::agent::router`] for why it lives here rather than in a
    /// wrapper. `None` is the desktop; a hub builds one with
    /// [`SshClient::with_agents`].
    route: Option<Arc<crate::agent::HostRouter>>,
    /// The `ssh` binary to spawn. `"ssh"` (resolved via `$PATH`) in
    /// production; tests point this at a fake script via
    /// [`SshClient::with_ssh_binary`] to drive mux-failure/retry behavior
    /// without a real host.
    ssh_bin: PathBuf,
    /// Per-host [`HostToolchain`] cache: when it was resolved, and the
    /// result. A positive result is kept for the process lifetime; a `None`
    /// (both shells failed) is retried after [`TOOLCHAIN_RETRY_AFTER`].
    toolchains: DashMap<String, (std::time::Instant, Option<HostToolchain>)>,
    /// Whether ssh calls share a per-host ControlMaster. [`mux_supported`]
    /// by default: on, except on Windows, whose OpenSSH has no ControlMaster.
    /// Off, every call is its own connection and nothing below touches a
    /// control socket (no `-O check`, no `-O exit`, no mux retry).
    mux: bool,
    /// Per-host cap on concurrent children when `mux` is off (see
    /// [`MAX_CONNECTIONS_PER_HOST_NO_MUX`]). Unused with a master.
    conn_limits: DashMap<String, Arc<tokio::sync::Semaphore>>,
    /// Per-host cap on concurrent LONG children when `mux` is off: one fewer
    /// than [`MAX_CONNECTIONS_PER_HOST_NO_MUX`], so long calls (see
    /// [`LONG_CALL_THRESHOLD`]) never hold every slot and a probe always
    /// finds one. Unused with a master.
    long_limits: DashMap<String, Arc<tokio::sync::Semaphore>>,
}

/// Without multiplexing every command is a whole SSH connection (Windows).
/// The reconcile, usage and repair ticks each fan out over hosts and
/// sessions, so without a cap one tick could start dozens of `ssh.exe` to the
/// same host at once, each a full handshake, and trip the server's
/// `MaxStartups`. At most this many run per host; the rest queue. One of
/// them is kept for short calls (the reconcile probe): long ones
/// ([`LONG_CALL_THRESHOLD`]) take at most one fewer. A WSL host is not
/// capped: its commands are `wsl.exe`, with no handshake to limit. The
/// attached terminal and the tunnels are separate processes and never wait.
pub const MAX_CONNECTIONS_PER_HOST_NO_MUX: usize = 4;

/// A call whose wall clock is above this (an upload, a move, a long script)
/// is long: without multiplexing it may hold only
/// `MAX_CONNECTIONS_PER_HOST_NO_MUX - 1` of a host's slots at once.
pub const LONG_CALL_THRESHOLD: Duration = Duration::from_secs(60);

/// Environment variable naming the `ssh` program to run, overriding the
/// default below: a Cygwin or MSYS2 `ssh.exe`, or any other build.
pub const SSH_BINARY_ENV: &str = "CLAUDE_FLEET_SSH";

/// The `ssh` program fleet runs, for every probe, the attached terminal and
/// the tunnels alike: `$CLAUDE_FLEET_SSH` when set, else, on Windows,
/// `%SystemRoot%\System32\OpenSSH\ssh.exe` when it is there, else `ssh`
/// from PATH.
///
/// Why Windows does not simply take the first `ssh` on PATH: a machine with
/// Git for Windows, MSYS2 or Cygwin often has theirs ahead of the system one,
/// and each of those reads a different home (`~/.ssh`), talks to a different
/// agent, and knows nothing of the Windows `ssh-agent` service the user
/// loaded their key into. Under `BatchMode=yes` that surfaces only as
/// "Permission denied (publickey)" on some calls and not others — whichever
/// resolved which binary. One deterministic choice, overridable, instead.
pub fn default_ssh_binary() -> PathBuf {
    if let Some(p) = std::env::var_os(SSH_BINARY_ENV).and_then(|v| ssh_override(&v)) {
        return p;
    }
    if cfg!(windows) {
        if let Some(p) = windows_openssh() {
            return p;
        }
    }
    PathBuf::from("ssh")
}

/// A `CLAUDE_FLEET_SSH` value as a path: blanks around it and one pair of
/// surrounding quotes dropped. Windows' "Copy as path" puts quotes around a
/// path, and a value set as `"C:\Program Files\…\ssh.exe"` otherwise
/// names a program that cannot exist. `None` for a value that is empty
/// once trimmed, which leaves the default in place.
fn ssh_override(value: &std::ffi::OsStr) -> Option<PathBuf> {
    let s = value.to_string_lossy();
    let s = s.trim();
    let s = ['"', '\'']
        .iter()
        .find_map(|q| s.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)))
        .unwrap_or(s)
        .trim();
    (!s.is_empty()).then(|| PathBuf::from(s))
}

/// `%SystemRoot%\System32\OpenSSH\ssh.exe`, when it exists.
pub fn windows_openssh() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("SystemRoot")?)
        .join("System32")
        .join("OpenSSH")
        .join("ssh.exe");
    p.is_file().then_some(p)
}

/// Whether this platform's `ssh` can multiplex (ControlMaster over a Unix
/// socket). Win32-OpenSSH cannot, so a Windows desktop runs every call as a
/// fresh connection — see docs/windows.md for what that costs and why
/// hub-client mode is the recommended setup there.
pub const fn mux_supported() -> bool {
    cfg!(unix)
}

/// RAII decrement for `SshClientInner::in_flight`.
struct InFlight<'a> {
    inner: &'a SshClientInner,
    host: String,
}

impl<'a> InFlight<'a> {
    fn enter(inner: &'a SshClientInner, host: &str) -> Self {
        *inner.in_flight.entry(host.to_string()).or_insert(0) += 1;
        Self {
            inner,
            host: host.to_string(),
        }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(mut n) = self.inner.in_flight.get_mut(&self.host) {
            *n = n.saturating_sub(1);
        }
    }
}

/// Cheaply cloneable SSH client. Clones share the same underlying state via
/// `Arc`.
#[derive(Clone)]
pub struct SshClient {
    inner: Arc<SshClientInner>,
}

impl SshClient {
    /// An SSH-only client: every host is reached over SSH, and no store is
    /// ever consulted. This is what the desktop builds.
    pub fn new() -> Self {
        Self::build(None)
    }

    /// [`SshClient::new`] with multiplexing forced on or off rather than
    /// left to [`mux_supported`]: how a test pins either platform's flags.
    pub fn new_with_mux(mux: bool) -> Self {
        Self::build_with(None, default_ssh_binary(), mux)
    }

    /// Whether this client shares a ControlMaster per host.
    pub fn multiplexes(&self) -> bool {
        self.inner.mux
    }

    /// A client that routes each host to its own transport: a host row whose
    /// `transport` is `'agent'` is reached through the agent connected in
    /// `agents` under that host's fleet alias, and every other host is
    /// reached over SSH exactly as before.
    ///
    /// This is what a hub builds. The registry comes back out of
    /// [`SshClient::agent_registry`] so the `/agent` endpoint can register
    /// connections on the same one.
    pub fn with_agents(
        agents: Arc<crate::agent::AgentRegistry>,
        store: Arc<std::sync::Mutex<crate::store::Store>>,
    ) -> Self {
        let transport = Arc::new(crate::agent::AgentTransport::new(agents));
        Self::build(Some(crate::agent::HostRouter::new(transport, store)))
    }

    fn build(route: Option<Arc<crate::agent::HostRouter>>) -> Self {
        Self::build_with(route, default_ssh_binary(), mux_supported())
    }

    fn build_with(
        route: Option<Arc<crate::agent::HostRouter>>,
        ssh_bin: PathBuf,
        mux: bool,
    ) -> Self {
        Self {
            inner: Arc::new(SshClientInner {
                seen: DashMap::new(),
                homes: DashMap::new(),
                in_flight: DashMap::new(),
                master_resets: DashMap::new(),
                route,
                ssh_bin,
                toolchains: DashMap::new(),
                mux,
                conn_limits: DashMap::new(),
                long_limits: DashMap::new(),
            }),
        }
    }

    /// An SSH-only client (no agent routing) that spawns `path` instead of
    /// `ssh`. For tests: point it at a fake `ssh` script to exercise
    /// mux-failure detection and the one-retry-after-reset path without a
    /// real host.
    pub fn with_ssh_binary(path: impl Into<PathBuf>) -> Self {
        Self::build_with(None, path.into(), mux_supported())
    }

    /// [`SshClient::with_ssh_binary`] with multiplexing forced on or off.
    #[cfg(all(test, unix))]
    fn with_ssh_binary_and_mux(path: impl Into<PathBuf>, mux: bool) -> Self {
        Self::build_with(None, path.into(), mux)
    }

    /// A fresh `Command` for the configured ssh binary (`"ssh"` in
    /// production, a fake script under test — see
    /// [`SshClient::with_ssh_binary`]).
    ///
    /// stdin is null unless a caller pipes it (`run_child_io` does, for an
    /// upload): what `ssh -n` would do. The Windows release app has no stdin
    /// to inherit, and Win32-OpenSSH duplicates its stdin handle when the
    /// session opens.
    fn ssh_command(&self) -> tokio::process::Command {
        let mut cmd = crate::proc::command(&self.inner.ssh_bin);
        cmd.stdin(std::process::Stdio::null());
        cmd
    }

    /// The command that runs `args` on `host`: `ssh <opts> -- <host> <args>`,
    /// or, for a WSL distribution found on this machine
    /// ([`crate::wsl::distro_for`]), `wsl.exe` running the same words under
    /// `sh -c`, where `opts` (ssh's own) do not apply.
    fn remote_command(
        &self,
        host: &str,
        opts: &[String],
        args: &[&str],
    ) -> tokio::process::Command {
        if let Some(distro) = crate::wsl::distro_for(host) {
            return crate::wsl::command(&distro, args);
        }
        let mut cmd = self.ssh_command();
        cmd.args(opts);
        // `--` ends option parsing — the host can never be read as an ssh
        // option even if validation upstream were bypassed.
        cmd.arg("--").arg(host).args(args);
        cmd
    }

    /// What every ssh entry point does before building its command: mark
    /// `host` seen, wait for a WSL detection it may depend on
    /// ([`crate::wsl::settled_for`]), and return the mux options for
    /// [`SshClient::remote_command`].
    async fn prepare(&self, host: &str, connect_timeout: Duration) -> Vec<String> {
        self.inner.seen.insert(host.to_string(), ());
        crate::wsl::settled_for(host).await;
        self.mux_opts(host, connect_timeout)
    }

    /// The `ssh` program this client runs (see [`default_ssh_binary`]).
    pub fn ssh_binary(&self) -> &Path {
        &self.inner.ssh_bin
    }

    /// The registry this client routes agent hosts through, if it has one.
    /// The hub's `/agent` endpoint registers live connections on it.
    pub fn agent_registry(&self) -> Option<&Arc<crate::agent::AgentRegistry>> {
        Some(self.inner.route.as_ref()?.agent().registry())
    }

    /// The alias to address this host's agent by, or `None` to use SSH.
    ///
    /// One store read per call, by value: see [`crate::agent::router`]. Every
    /// method below starts here, so a host that moves between transports is
    /// followed on the next call rather than for the life of a cached
    /// decision.
    pub(crate) fn agent_route(&self, host: &str) -> Option<String> {
        self.inner.route.as_ref()?.agent_alias(host)
    }

    /// Whether commands for `host` go through its fleet-agent rather than
    /// this machine's `ssh` (an agent-transport host this process serves).
    pub fn routes_through_agent(&self, host: &str) -> bool {
        self.agent_route(host).is_some()
    }

    /// The agent transport. Only ever reached after [`Self::agent_route`] has
    /// said `Some`, so the `expect` is unreachable for any caller below.
    fn agent(&self) -> &Arc<crate::agent::AgentTransport> {
        self.inner
            .route
            .as_ref()
            .expect("agent_route answered Some, so a router is installed")
            .agent()
    }

    /// Resolve `$HOME` on a remote host, cached for the lifetime of the app.
    /// The first call pays one `printenv HOME` round-trip; later calls return
    /// the cached value. Errors are not cached — a transient failure retries.
    pub async fn remote_home(&self, host: &str) -> Result<String, IpcError> {
        if let Some(alias) = self.agent_route(host) {
            // The agent transport keeps its own per-host cache, so this does
            // not pay the round trip twice either.
            return self.agent().remote_home(&alias).await;
        }
        if let Some(home) = self.inner.homes.get(host) {
            return Ok(home.clone());
        }
        let out = self
            .run(host, &["printenv", "HOME"], Duration::from_secs(5))
            .await?;
        let home = home_from_output(host, &out)?;
        self.inner.homes.insert(host.to_string(), home.clone());
        Ok(home)
    }

    /// Returns the dedicated ControlPath for a host. Side effect: creates the
    /// parent dir (locked to 0700) if missing.
    pub fn control_path(&self, host: &str) -> PathBuf {
        let dir = cache_dir();
        // best-effort: ignore errors (ssh falls back to a fresh connection
        // if the dir doesn't exist).
        let _ = std::fs::create_dir_all(&dir);
        // Lock the directory to 0700: the ControlMaster sockets inside it are
        // authenticated SSH channels to every configured host. On a shared
        // machine a 0755 dir would let another local user reach them.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        control_socket(&dir, host, "")
    }

    /// The `-o` flags shared by every multiplexed ssh invocation.
    ///
    /// Multiplexing is left out — every call connects on its own, as on
    /// Windows — when the socket directory is not private to this user (see
    /// [`control_dir_is_private`]). With
    /// `ControlMaster=auto` + `ControlPersist`, ssh creates the master on the
    /// first call and reuses/recreates it as needed — no app-side bookkeeping.
    ///
    /// Without multiplexing (Windows) the three `Control*` pairs are left out
    /// and the rest is the same: every call then connects on its own, so
    /// `ConnectTimeout` bounds each one.
    pub fn mux_opts(&self, host: &str, timeout: Duration) -> Vec<String> {
        let mut opts: Vec<String> = Vec::new();
        let path = self.control_path(host);
        if self.inner.mux && path.parent().is_some_and(control_dir_is_private) {
            opts.extend([
                "-o".into(),
                "ControlMaster=auto".into(),
                "-o".into(),
                format!("ControlPath={}", path.display()),
                "-o".into(),
                "ControlPersist=10m".into(),
            ]);
        }
        opts.extend([
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            format!("ConnectTimeout={}", timeout.as_secs().max(1)),
            // Keepalive so a wedged connection self-terminates instead of
            // hanging forever. `ConnectTimeout` only bounds the INITIAL connect
            // of a fresh master; when a later call multiplexes onto an EXISTING
            // master no connect happens, so without keepalives a black-holed
            // master (peer gone silently — laptop sleep/wake, network switch,
            // remote reboot) leaves both the master and its sessions blocked
            // indefinitely. 5s × 2 ⇒ the master gives up ~10s after the peer
            // goes quiet, exits, and subsequent calls reconnect cleanly.
            "-o".into(),
            "ServerAliveInterval=5".into(),
            "-o".into(),
            "ServerAliveCountMax=2".into(),
            // The alias is the user's own `~/.ssh/config` block, and fleet's
            // connection is not their login (review w20-4, what scp and sftp
            // do): its `LocalForward` / `RemoteForward` would be bound by
            // fleet's long-lived master (theirs then fails, or fleet's does
            // under `ExitOnForwardFailure`), a `RemoteCommand` makes every
            // call exit 255, and `RequestTTY` folds stderr into stdout.
            "-o".into(),
            "ClearAllForwardings=yes".into(),
            "-o".into(),
            "RemoteCommand=none".into(),
            "-o".into(),
            "RequestTTY=no".into(),
        ]);
        opts
    }

    /// The attached terminal's own ControlPath: a probe's master reset must
    /// never take the user's terminal down with it.
    pub fn control_path_for_pty(&self, host: &str) -> PathBuf {
        let path = self.control_path(host);
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        control_socket(&dir, host, "-tty")
    }

    /// `mux_opts` for the interactive attach: its own socket, a keepalive
    /// that tolerates a 45s stall (Wi-Fi roam, VPN rekey) instead of 10s, and
    /// no `BatchMode`.
    ///
    /// The attach is the one ssh call with a person at a terminal, so ssh may
    /// ask what a probe cannot answer: under `BatchMode=yes` a host whose key
    /// this machine has not recorded (a host only the hub or an agent had
    /// reached so far) died with a bare "Host key verification failed."
    /// instead of ssh's own "Are you sure you want to continue connecting"
    /// question. `StrictHostKeyChecking` is left at ssh's default (`ask`), so
    /// a key is recorded only when the user says yes and a CHANGED key is
    /// still refused.
    ///
    /// Rewrites `mux_opts`'s `-o`/value pairs in place, so it relies on every
    /// entry there being exactly that shape (`chunks_mut(2)`) — true today
    /// (see `mux_opts`) and worth re-checking if that function's option list
    /// ever grows a bare flag.
    pub fn mux_opts_for_pty(&self, host: &str, timeout: Duration) -> Vec<String> {
        let mut opts = self.mux_opts(host, timeout);
        for pair in opts.chunks_mut(2) {
            match pair[1].as_str() {
                s if s.starts_with("ControlPath=") => {
                    pair[1] = format!("ControlPath={}", self.control_path_for_pty(host).display())
                }
                "ServerAliveInterval=5" => pair[1] = "ServerAliveInterval=15".into(),
                "ServerAliveCountMax=2" => pair[1] = "ServerAliveCountMax=3".into(),
                _ => {}
            }
        }
        // The attach asks for its terminal itself (`-tt`); the first value
        // ssh reads for an option wins, so `RequestTTY=no` must not be here.
        // Nor `BatchMode=yes`: the attach lets ssh ask about an unknown host
        // key in the terminal.
        opts.chunks(2)
            .filter(|pair| pair[1] != "RequestTTY=no" && pair[1] != "BatchMode=yes")
            .flatten()
            .cloned()
            .collect()
    }

    /// Wall-clock bound applied to `run` / `run_cancellable` when the caller
    /// gives only a connect timeout. `ConnectTimeout` covers ONLY the initial
    /// TCP/SSH handshake of a fresh master; a command that hangs AFTER connect
    /// (wedged ControlMaster after laptop sleep, a stuck remote `tmux`) is not
    /// bounded by it at all. Three times the connect budget, floored at 30s,
    /// is generous for every probe/tmux round-trip the app makes while still
    /// guaranteeing the caller regains control.
    pub fn default_wall_clock(connect_timeout: Duration) -> Duration {
        (connect_timeout * 3).max(DEFAULT_WALL_CLOCK_FLOOR)
    }

    /// Run a command on `host`, multiplexing through the ControlMaster.
    /// Returns the full Output for callers to inspect stdout/stderr.
    ///
    /// `timeout` is the ssh `ConnectTimeout`; the whole command is additionally
    /// bounded by `default_wall_clock(timeout)` — see `run_bounded`.
    pub async fn run(
        &self,
        host: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<Output, IpcError> {
        // No route hook here: `run_bounded` has one, and this is a pure
        // delegation to it.
        self.run_bounded(host, args, timeout, Self::default_wall_clock(timeout))
            .await
    }

    /// `run` with an explicit wall-clock bound. When `wall_clock` elapses the
    /// ssh child is killed and reaped, the host's ControlMaster is told to
    /// exit (best effort, so the next call rebuilds a fresh one instead of
    /// multiplexing onto the wedged master again), and `E_SSH_TIMEOUT` is
    /// returned.
    ///
    /// When the command instead exits 255 because the ControlMaster died
    /// under it (laptop sleep, roaming, the remote sshd restarting — see
    /// [`is_mux_failure`]), the command is retried exactly once, with
    /// whatever remains of `wall_clock` (floored at 5s). Before retrying, the
    /// master is checked (`ssh -O check`): only if it does NOT answer is it
    /// reset — a mux failure on this command does not mean a sibling command
    /// multiplexed through the same master is also dead, so a still-healthy
    /// master is left alone. A dead host (255 for any other reason) is
    /// returned as-is, not retried.
    pub async fn run_bounded(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
    ) -> Result<Output, IpcError> {
        if let Some(alias) = self.agent_route(host) {
            return self
                .agent()
                .run_bounded(&alias, args, connect_timeout, wall_clock)
                .await;
        }
        let mux_opts = self.prepare(host, connect_timeout).await;
        let build = || self.remote_command(host, &mux_opts, args);
        self.run_with_mux_retry(host, build, wall_clock, None, "E_SSH", None)
            .await
    }

    /// [`run_bounded`](Self::run_bounded) over SSH even for a host whose
    /// transport is the agent: the one way to a host whose agent is not
    /// connected (autofix's agent restart, `FixPlan::RestartAgent`). Never
    /// for `local`, which has no ssh destination.
    pub async fn run_over_ssh(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
    ) -> Result<Output, IpcError> {
        if host == crate::service::projects::LOCAL_HOST {
            return Err(IpcError::new(
                codes::E_INVALID,
                "the local host is not reached over ssh",
            ));
        }
        let mux_opts = self.prepare(host, connect_timeout).await;
        let build = || self.remote_command(host, &mux_opts, args);
        self.run_with_mux_retry(host, build, wall_clock, None, "E_SSH", None)
            .await
    }

    /// `run_bounded` with stdout and stderr each capped at `max_output`
    /// bytes. Output past the cap is read and discarded (so the child never
    /// blocks on a full pipe) rather than buffered, so a compromised host or
    /// a noisy login profile cannot stream unbounded data into the app for
    /// the whole wall clock.
    pub async fn run_bounded_capped(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
        max_output: usize,
    ) -> Result<Output, IpcError> {
        if let Some(alias) = self.agent_route(host) {
            return self
                .agent()
                .run_bounded_capped(&alias, args, connect_timeout, wall_clock, max_output)
                .await;
        }
        let mux_opts = self.prepare(host, connect_timeout).await;
        let build = || self.remote_command(host, &mux_opts, args);
        self.run_with_mux_retry(host, build, wall_clock, None, "E_SSH", Some(max_output))
            .await
    }

    /// `run_bounded_capped` with `stdin` written to the remote command and
    /// then closed (see [`SshExec::run_with_stdin`]). Not retried on a mux
    /// failure: the bytes may already have been consumed. A fleet-agent host
    /// takes it through its exec frame (text only; see
    /// `AgentTransport::run_with_stdin`). The `local` host is a local spawn
    /// under [`ensure_local_allowed`], as in [`run_shell`] — never
    /// `ssh local`, which resolves nothing (or, with an `~/.ssh/config`
    /// entry of that name, the wrong machine).
    ///
    /// [`ensure_local_allowed`]: crate::service::hub::ensure_local_allowed
    pub async fn run_with_stdin(
        &self,
        host: &str,
        args: &[&str],
        stdin: Vec<u8>,
        connect_timeout: Duration,
        wall_clock: Duration,
        max_output: usize,
    ) -> Result<Output, IpcError> {
        if host == crate::service::projects::LOCAL_HOST {
            crate::service::hub::ensure_local_allowed(host)?;
            return run_local_with_stdin(args, stdin, wall_clock, max_output).await;
        }
        if let Some(alias) = self.agent_route(host) {
            return self
                .agent()
                .run_with_stdin(&alias, args, stdin, connect_timeout, wall_clock, max_output)
                .await;
        }
        let mux_opts = self.prepare(host, connect_timeout).await;
        let cmd = self.remote_command(host, &mux_opts, args);
        self.run_child_io(
            host,
            cmd,
            wall_clock,
            None,
            "E_SSH",
            Some(max_output),
            Some(stdin),
        )
        .await
    }

    /// `run_bounded` raced against a `CancellationToken`, for a long-running
    /// script that must keep an independent connect timeout / wall-clock
    /// pair (see `run_bounded`'s doc comment) while still being abortable —
    /// `run_cancellable` cannot be reused here because it derives its wall
    /// clock as `3 × connect_timeout`, which would silently reintroduce the
    /// coupled-timeout bug `run_bounded` exists to avoid. Same kill/reap
    /// semantics as `run_cancellable`: `E_CANCELLED` when `token` fires
    /// first, `E_SSH_TIMEOUT` when `wall_clock` elapses first.
    pub async fn run_bounded_cancellable(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError> {
        if let Some(alias) = self.agent_route(host) {
            return self
                .agent()
                .run_bounded_cancellable(&alias, args, connect_timeout, wall_clock, token)
                .await;
        }
        let mux_opts = self.prepare(host, connect_timeout).await;
        let build = || self.remote_command(host, &mux_opts, args);
        self.run_with_mux_retry(host, build, wall_clock, Some(token), "E_SSH", None)
            .await
    }

    /// Same as `run` but races the SSH child against a `CancellationToken`.
    /// When the token fires before the command finishes, the child is sent
    /// SIGKILL via `start_kill` and explicitly `wait`ed so the OS reaps the
    /// process (no zombie left behind). Returns `Err(E_CANCELLED)`. The same
    /// wall-clock bound as `run` applies on top (`E_SSH_TIMEOUT`).
    ///
    /// We do NOT rely on `kill_on_drop` alone because tokio's drop guard
    /// only sends the signal — it doesn't await the wait — so the child
    /// would linger as a zombie until init reaps it (or never, if the
    /// runtime keeps running). Explicit kill+wait fixes that.
    pub async fn run_cancellable(
        &self,
        host: &str,
        args: &[&str],
        timeout: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError> {
        if let Some(alias) = self.agent_route(host) {
            return self
                .agent()
                .run_cancellable(&alias, args, timeout, token)
                .await;
        }
        let mux_opts = self.prepare(host, timeout).await;
        let build = || self.remote_command(host, &mux_opts, args);
        self.run_with_mux_retry(
            host,
            build,
            Self::default_wall_clock(timeout),
            Some(token),
            "E_SSH",
            None,
        )
        .await
    }

    /// Upload a local file to `remote_path` on `host` by piping its bytes into
    /// [`atomic_upload_command`] over the ControlMaster. The remote parent
    /// directory must already exist (caller `mkdir -p`s it). Returns Err on a
    /// non-zero ssh/cat exit. Uses the same `-o` muxing as `run`. Bounded by
    /// `UPLOAD_WALL_CLOCK` (uploads legitimately outlive a probe's budget).
    pub async fn upload_file(
        &self,
        host: &str,
        local_path: &Path,
        remote_path: &str,
        timeout: Duration,
    ) -> Result<(), IpcError> {
        if let Some(alias) = self.agent_route(host) {
            return self
                .agent()
                .upload_file(&alias, local_path, remote_path, timeout)
                .await;
        }
        let mux_opts = self.prepare(host, timeout).await;
        let file = std::fs::File::open(local_path).map_err(|e| {
            IpcError::new(
                codes::E_UPLOAD,
                format!("open {}: {e}", local_path.display()),
            )
        })?;
        // The remote login shell runs `sh -c '<script>'`, the script reading
        // the piped file from stdin into a temp file beside the target.
        let len = file.metadata().map(|m| m.len()).map_err(|e| {
            IpcError::new(
                codes::E_UPLOAD,
                format!("stat {}: {e}", local_path.display()),
            )
        })?;
        let remote_cmd = atomic_upload_command(remote_path, len);
        let mut cmd = self.remote_command(host, &mux_opts, &[&remote_cmd]);
        cmd.stdin(std::process::Stdio::from(file));
        let out = self
            .run_child(host, cmd, UPLOAD_WALL_CLOCK, None, "E_UPLOAD")
            .await?;
        if !out.status.success() {
            // ssh's own 255: the host was not reached (review w18-4).
            if let Some(e) = host_unreached(host, &out) {
                return Err(e);
            }
            return Err(IpcError::new(
                codes::E_UPLOAD,
                format!(
                    "upload to {host} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
        Ok(())
    }

    /// Spawn `cmd` and wait for it under three exits, in priority order
    /// (`biased` select, so a cancel that races the deadline always wins):
    ///
    /// 1. `token` fired → kill + reap the child, `Err(E_CANCELLED)`.
    /// 2. `wall_clock` elapsed → kill + reap the child, then — ONLY if no
    ///    other command is in flight on this host AND the master fails an
    ///    `ssh -O check` — tell the ControlMaster to exit (`reset_master`).
    ///    `Err(E_SSH_TIMEOUT)`. The master is shared with the user's attached
    ///    PTY (`pty.rs`) and any concurrent upload/probe, so a merely slow
    ///    command must never tear it down; only a wedged one may. Because
    ///    of the check + exit requests, a timed-out call can take up to
    ///    `wall_clock + 2 × MASTER_RESET_TIMEOUT` before returning.
    /// 3. child exited → `Ok(Output)`.
    ///
    /// `spawn_code` is the error code used for a spawn/wait failure so
    /// upload keeps reporting `E_UPLOAD` while everything else is `E_SSH`.
    /// stdout/stderr are drained by two reader tasks so a chatty child can
    /// never block on a full pipe while we wait on it.
    ///
    /// Not ssh-specific: tests drive it with `sh -c 'sleep N'` to prove the
    /// timeout arm without a real host.
    pub(crate) async fn run_child(
        &self,
        host: &str,
        cmd: tokio::process::Command,
        wall_clock: Duration,
        token: Option<CancellationToken>,
        spawn_code: &str,
    ) -> Result<Output, IpcError> {
        self.run_child_capped(host, cmd, wall_clock, token, spawn_code, None)
            .await
    }

    /// `run_child` with an optional per-stream byte cap (see
    /// `run_bounded_capped`). `None` keeps the uncapped behaviour.
    pub(crate) async fn run_child_capped(
        &self,
        host: &str,
        cmd: tokio::process::Command,
        wall_clock: Duration,
        token: Option<CancellationToken>,
        spawn_code: &str,
        max_output: Option<usize>,
    ) -> Result<Output, IpcError> {
        self.run_child_io(host, cmd, wall_clock, token, spawn_code, max_output, None)
            .await
    }

    /// `run_child_capped`, optionally writing `stdin` to the child and then
    /// closing it (a writer task, so a child that never reads cannot block
    /// the wait; the wall clock still bounds everything).
    #[allow(clippy::too_many_arguments)]
    async fn run_child_io(
        &self,
        host: &str,
        mut cmd: tokio::process::Command,
        wall_clock: Duration,
        token: Option<CancellationToken>,
        spawn_code: &str,
        max_output: Option<usize>,
        stdin: Option<Vec<u8>>,
    ) -> Result<Output, IpcError> {
        // One deadline for the whole call: the wait for a slot and the child
        // share `wall_clock`, so a queued call never takes twice as long.
        let deadline = tokio::time::Instant::now() + wall_clock;
        // Queued behind the host's other connections (no mux only). The wait
        // is bounded by the deadline, and a cancel ends it.
        let _slot = match &token {
            Some(t) => tokio::select! {
                biased;
                _ = t.cancelled() => {
                    return Err(IpcError::new(codes::E_CANCELLED, format!("ssh {host} cancelled")));
                }
                slot = self.connection_slot(host, wall_clock, deadline) => slot?,
            },
            None => self.connection_slot(host, wall_clock, deadline).await?,
        };
        let in_flight = InFlight::enter(&self.inner, host);
        if stdin.is_some() {
            cmd.stdin(std::process::Stdio::piped());
        }
        let mut child = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Belt-and-suspenders: if a kill arm panics before reaping we
            // still want the OS to clean up the child eventually.
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| IpcError::new(spawn_code, spawn_error_message(host, &e)))?;

        // Take stdout/stderr handles BEFORE moving `child` into the wait —
        // reader tasks keep the pipes drained so the child can't block on a
        // full pipe.
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_task = tokio::spawn(read_capped(stdout, max_output));
        let stderr_task = tokio::spawn(read_capped(stderr, max_output));
        if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = pipe.write_all(&bytes).await;
                let _ = pipe.shutdown().await;
                // `pipe` drops here: EOF for the remote command.
            });
        }

        // Without a token this arm never fires; `select!` still needs a
        // future, so use a pending one.
        let cancelled = async {
            match token {
                Some(t) => t.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };

        // Kill + reap, then abort the pipe readers. They would normally
        // finish on EOF once the child dies, but a grandchild inheriting the
        // fd could keep a pipe open and leak the task.
        let kill_and_reap = |mut child: tokio::process::Child| async move {
            let _ = child.start_kill();
            let _ = child.wait().await;
        };

        tokio::select! {
            // Priority order as documented: cancel beats deadline beats exit.
            biased;
            _ = cancelled => {
                kill_and_reap(child).await;
                stdout_task.abort();
                stderr_task.abort();
                Err(IpcError::new(codes::E_CANCELLED, format!("ssh {host} cancelled")))
            }
            _ = tokio::time::sleep_until(deadline) => {
                kill_and_reap(child).await;
                stdout_task.abort();
                stderr_task.abort();
                // This call no longer counts as live on the host.
                drop(in_flight);
                let reset = self.maybe_reset_master(host).await;
                Err(wall_clock_error(host, wall_clock, reset))
            }
            status = child.wait() => {
                let status = status
                    .map_err(|e| IpcError::new(spawn_code, format!("ssh wait {host}: {e}")))?;
                let stdout = stdout_task.await.unwrap_or_default();
                let stderr = stderr_task.await.unwrap_or_default();
                Ok(Output { status, stdout, stderr })
            }
        }
    }

    /// A slot for one more connection to `host` when this client does not
    /// multiplex: `None` (no limit) with a master or for a WSL host (its
    /// commands are `wsl.exe`, no SSH handshake), else a permit of the
    /// host's semaphore, waited for until `deadline`. A call whose
    /// `wall_clock` is above [`LONG_CALL_THRESHOLD`] first takes one of the
    /// host's long permits, so long calls leave a slot for the probes.
    ///
    /// A wait that runs out is `E_SSH`, not `E_SSH_TIMEOUT`: nothing was
    /// spawned, so the command certainly did not run
    /// ([`codes::may_have_run`] is false).
    async fn connection_slot(
        &self,
        host: &str,
        wall_clock: Duration,
        deadline: tokio::time::Instant,
    ) -> Result<Option<ConnectionSlot>, IpcError> {
        if self.inner.mux || crate::wsl::is_wsl_host(host) {
            return Ok(None);
        }
        let semaphore = |map: &DashMap<String, Arc<tokio::sync::Semaphore>>, permits: usize| {
            map.entry(host.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(permits)))
                .clone()
        };
        let conn = semaphore(&self.inner.conn_limits, MAX_CONNECTIONS_PER_HOST_NO_MUX);
        let long = (wall_clock > LONG_CALL_THRESHOLD)
            .then(|| semaphore(&self.inner.long_limits, MAX_CONNECTIONS_PER_HOST_NO_MUX - 1));
        let acquire = async move {
            // The long permit first: a long call waiting for one holds no
            // connection slot meanwhile. The semaphores are never closed.
            let long = match long {
                Some(sem) => Some(sem.acquire_owned().await.ok()?),
                None => None,
            };
            let conn = conn.acquire_owned().await.ok()?;
            Some(ConnectionSlot {
                _long: long,
                _conn: conn,
            })
        };
        match tokio::time::timeout_at(deadline, acquire).await {
            Ok(slot) => Ok(slot),
            Err(_) => Err(IpcError::new(
                codes::E_SSH,
                format!(
                    "ssh {host}: no free connection within {}s ({MAX_CONNECTIONS_PER_HOST_NO_MUX} \
                     already open to this host)",
                    wall_clock.as_secs()
                ),
            )),
        }
    }

    /// Spawn `build()` under the wall clock; on a mux failure, check whether
    /// the master is actually still alive (`ssh -O check`) before touching
    /// it — a mux failure on ONE command does not mean the shared
    /// ControlMaster is dead, and a sibling command may be mid-flight
    /// through it right now. If the master still answers, it is left alone
    /// and the command is simply retried; only when it does NOT answer is
    /// it reset (counted). Either way the command runs once more with what
    /// is left of the wall clock (at least 5 s).
    async fn run_with_mux_retry(
        &self,
        host: &str,
        build: impl Fn() -> tokio::process::Command,
        wall_clock: Duration,
        token: Option<CancellationToken>,
        spawn_code: &str,
        max_output: Option<usize>,
    ) -> Result<Output, IpcError> {
        let started = tokio::time::Instant::now();
        let first = self
            .run_child_capped(
                host,
                build(),
                wall_clock,
                token.clone(),
                spawn_code,
                max_output,
            )
            .await?;
        // Without a master an exit 255 is a failed connection, not a dead
        // mux: nothing to check, reset or retry.
        if !self.inner.mux || !is_mux_failure(&first) {
            return Ok(first);
        }
        if self.master_alive(host).await {
            tracing::debug!(host = %host, "[ssh] master answers; retrying without a reset");
        } else {
            tracing::warn!(
                host = %host,
                "[ssh] the ControlMaster died under a command; resetting it and retrying once"
            );
            *self
                .inner
                .master_resets
                .entry(host.to_string())
                .or_insert(0) += 1;
            self.reset_master(host).await;
        }
        let left = wall_clock
            .saturating_sub(started.elapsed())
            .max(Duration::from_secs(5));
        self.run_child_capped(host, build(), left, token, spawn_code, max_output)
            .await
    }

    /// Number of `run_child` calls currently live on `host` (excluding any
    /// the caller has already dropped its guard for).
    fn others_in_flight(&self, host: &str) -> usize {
        self.inner.in_flight.get(host).map(|n| *n).unwrap_or(0)
    }

    /// How many times `maybe_reset_master` actually reset a master since
    /// launch, across all hosts.
    pub fn master_reset_count(&self) -> usize {
        self.inner.master_resets.iter().map(|e| *e.value()).sum()
    }

    /// Per-host [`Self::master_reset_count`], ordered by host alias. Only
    /// hosts that had at least one reset appear.
    pub fn master_reset_counts(&self) -> std::collections::BTreeMap<String, usize> {
        self.inner
            .master_resets
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect()
    }

    /// After a wall-clock timeout on `host`: decide whether the shared
    /// ControlMaster is wedged and, only then, reset it. Returns whether a
    /// reset happened.
    ///
    /// Skipped while other commands are live on the host (they would lose
    /// their channels) and when the master still answers `ssh -O check`
    /// within `MASTER_RESET_TIMEOUT` (the timed-out command was slow, not
    /// the transport). The user's attached PTY in `pty.rs` has its OWN
    /// ControlPath (`control_path_for_pty`, via `mux_opts_for_pty`) and is
    /// deliberately outside this `-O check` and this reset — a probe's
    /// master dying must never take the attached terminal down with it.
    async fn maybe_reset_master(&self, host: &str) -> bool {
        if !self.inner.mux {
            return false;
        }
        if self.others_in_flight(host) > 0 {
            // warn: a timeout is a failure path, and this is its only log line
            // (the caller just gets E_SSH_TIMEOUT).
            tracing::warn!(
                host = %host,
                "[ssh] command timed out but other commands are in flight; keeping the master"
            );
            return false;
        }
        if self.master_alive(host).await {
            tracing::warn!(
                host = %host,
                "[ssh] command timed out but the master still answers; keeping it"
            );
            return false;
        }
        *self
            .inner
            .master_resets
            .entry(host.to_string())
            .or_insert(0) += 1;
        self.reset_master(host).await;
        true
    }

    /// `ssh -O check` against the host's ControlPath under
    /// `MASTER_RESET_TIMEOUT`. `true` only when the master answered
    /// successfully in time; a missing socket, a failed spawn, a non-zero
    /// exit or a hang all count as "not alive".
    async fn master_alive(&self, host: &str) -> bool {
        let path = self.control_path(host);
        let mut cmd = self.ssh_command();
        cmd.args([
            "-o",
            &format!("ControlPath={}", path.display()),
            "-O",
            "check",
            "--",
            host,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
        let Ok(mut child) = cmd.spawn() else {
            return false;
        };
        match tokio::time::timeout(MASTER_RESET_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) => status.success(),
            Ok(Err(_)) => false,
            Err(_elapsed) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                false
            }
        }
    }

    /// Ask the host's ControlMaster to exit (`ssh -O exit`) so the next call
    /// establishes a fresh one. Best effort with its own short bound: a
    /// wedged master may not even answer the control socket, in which case
    /// the request is killed and ssh's own keepalive reaps the master later.
    /// Also removes the socket file so `ControlMaster=auto` cannot attach to
    /// a dead master that never answered the exit request.
    pub(crate) async fn reset_master(&self, host: &str) {
        if !self.inner.mux {
            return;
        }
        let path = self.control_path(host);
        let mut cmd = self.ssh_command();
        cmd.args([
            "-o",
            &format!("ControlPath={}", path.display()),
            "-O",
            "exit",
            "--",
            host,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
        let Ok(mut child) = cmd.spawn() else {
            return;
        };
        if tokio::time::timeout(MASTER_RESET_TIMEOUT, child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Tell every touched host's master to exit. Called from Tauri on_exit so
    /// we don't leak persistent ssh processes after the app closes.
    ///
    /// Synchronous (it runs from a sync on_exit hook) and fire-and-forget:
    /// `spawn()` not `status()` so quit isn't serialised on N round-trips,
    /// and ControlPersist would reap an un-exited master anyway.
    pub fn shutdown_all(&self) {
        if !self.inner.mux {
            return;
        }
        let hosts: Vec<String> = self.inner.seen.iter().map(|e| e.key().clone()).collect();
        for host in hosts {
            for path in [self.control_path(&host), self.control_path_for_pty(&host)] {
                let _ = crate::proc::std_command(&self.inner.ssh_bin)
                    .args([
                        "-o",
                        &format!("ControlPath={}", path.display()),
                        "-O",
                        "exit",
                        "--",
                        &host,
                    ])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
        }
    }

    /// The host's toolchain, resolved on first use and cached. `None` when
    /// neither an interactive nor a login shell answered — callers fall back
    /// to `bash -lc`; the miss itself is cached for
    /// [`TOOLCHAIN_RETRY_AFTER`].
    pub async fn toolchain(&self, host: &str) -> Option<HostToolchain> {
        // A retry after a miss: the host is usually still down, and saying
        // so again every five minutes is noise (264 lines a day for one
        // laptop off the LAN). The first miss warns; a retry's miss is debug.
        let mut retry = false;
        if let Some(entry) = self.inner.toolchains.get(host) {
            let (at, tc) = entry.value();
            if tc.is_some() || at.elapsed() < TOOLCHAIN_RETRY_AFTER {
                return tc.clone();
            }
            retry = true;
        }
        let mut resolved = None;
        for interactive in [true, false] {
            let script = toolchain_script(interactive);
            let args = ["sh", "-c", &crate::shell::quote(&script)];
            if let Ok(out) = self.run(host, &args, Duration::from_secs(10)).await {
                if out.status.success() {
                    resolved = parse_toolchain(&String::from_utf8_lossy(&out.stdout));
                    if resolved.is_some() {
                        break;
                    }
                }
            }
        }
        match &resolved {
            Some(tc) => {
                tracing::info!(host = %host, path = %tc.path, tmux = ?tc.tmux, claude = ?tc.claude, "[ssh] toolchain resolved")
            }
            None if retry => {
                tracing::debug!(host = %host, "[ssh] toolchain still could not be resolved; tmux calls stay on bash -lc")
            }
            None => {
                tracing::warn!(host = %host, "[ssh] toolchain could not be resolved; tmux calls stay on bash -lc")
            }
        }
        self.inner.toolchains.insert(
            host.to_string(),
            (std::time::Instant::now(), resolved.clone()),
        );
        resolved
    }

    #[cfg(all(test, unix))]
    pub(crate) fn forget_toolchain_for_tests(&self, host: &str) {
        self.inner.toolchains.remove(host);
    }
}

impl Default for SshClient {
    fn default() -> Self {
        Self::new()
    }
}

/// What the user's own shell knows about a host, resolved once: the login
/// `PATH` (Homebrew, `~/.local/bin`, nvm…), `$HOME`, and where `tmux` and
/// `claude` are. Lets every tmux call run under `sh -c` with that PATH
/// instead of paying for `bash -l` on each call, and lets a new pane inherit
/// the same PATH.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostToolchain {
    pub home: String,
    pub path: String,
    pub tmux: Option<String>,
    pub claude: Option<String>,
}

pub const TOOLCHAIN_MARKER: &str = "FLEET-TC";
/// A failed resolve is retried after this long, so one bad first contact
/// does not pin a host to the slow path for the process lifetime.
pub const TOOLCHAIN_RETRY_AFTER: Duration = Duration::from_secs(300);

/// The script that prints the toolchain, run by the user's shell. The
/// interactive variant (`-ilc`) sees `.zshrc`/`.bashrc` PATH additions, which
/// is where Homebrew and `cl` usually live on a Mac; the login variant
/// (`-lc`) is the fallback when an rc file misbehaves without a tty. Noise
/// from rc files is harmless: only marked lines are read.
///
/// The shell is `$SHELL`, else the account's login shell from the passwd
/// database, else `/bin/sh`. `ssh` always sets `$SHELL`; `wsl.exe --exec`
/// does not, and a `/bin/sh -lc` there never reads the `.bashrc` / `.zshrc`
/// that puts `~/.local/bin` (where Claude Code installs) on PATH.
/// Prepended to a check run under a plain `bash -lc` (the add-host checks,
/// the probe, Host detail's checklist): the directories Homebrew and Claude
/// Code install into, which are often on the interactive shell's PATH only
/// (`.zshrc`/`.zprofile`) — where sessions find them (review w13-6).
/// Appended, so whatever the login PATH finds first still wins.
pub const TOOL_PATH_PREFIX: &str =
    "PATH=\"$PATH:/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin\"; export PATH; ";

pub fn toolchain_script(interactive: bool) -> String {
    let flags = if interactive { "-ilc" } else { "-lc" };
    let inner = format!(
        "printf '{m} home=%s\\n{m} path=%s\\n{m} tmux=%s\\n{m} claude=%s\\n' \"$HOME\" \"$PATH\" \"$(command -v tmux 2>/dev/null || true)\" \"$(command -v claude 2>/dev/null || true)\"",
        m = TOOLCHAIN_MARKER
    );
    format!(
        "s=\"${{SHELL:-$(getent passwd \"$(id -un)\" 2>/dev/null | cut -d: -f7)}}\"; \
         \"${{s:-/bin/sh}}\" {flags} {} </dev/null 2>/dev/null",
        crate::shell::quote(&inner)
    )
}

pub fn parse_toolchain(stdout: &str) -> Option<HostToolchain> {
    let mut home = None;
    let mut path = None;
    let mut tmux = None;
    let mut claude = None;
    for line in stdout.lines() {
        let Some(rest) = line
            .strip_prefix(TOOLCHAIN_MARKER)
            .and_then(|r| r.strip_prefix(' '))
        else {
            continue;
        };
        let Some((k, v)) = rest.split_once('=') else {
            continue;
        };
        let v = v.trim().to_string();
        match k {
            "home" if !v.is_empty() => home = Some(v),
            "path" if !v.is_empty() => path = Some(v),
            "tmux" if v.starts_with('/') => tmux = Some(v),
            "claude" if v.starts_with('/') => claude = Some(v),
            _ => {}
        }
    }
    Some(HostToolchain {
        home: home?,
        path: path?,
        tmux,
        claude,
    })
}

/// Drain `stream` to EOF, keeping at most `cap` bytes (all of them for
/// `None`). Bytes past the cap are read and dropped so the child keeps
/// running instead of blocking on a full pipe.
async fn read_capped<R>(stream: Option<R>, cap: Option<usize>) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let Some(mut s) = stream else {
        return buf;
    };
    match cap {
        None => {
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf).await;
        }
        Some(cap) => {
            let mut chunk = [0u8; 8192];
            loop {
                match tokio::io::AsyncReadExt::read(&mut s, &mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = cap.saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
        }
    }
    buf
}

/// Run `script` through `bash -lc` on `host`: a local spawn for `"local"`,
/// otherwise one ssh hop with the script quoted for the remote login shell.
/// Bounded the way [`SshExec::run`] is — `timeout` is the connect budget and
/// the wall clock derives from it. The local spawn is killed at the wall
/// clock and reports `E_TIMEOUT`; a failed spawn is `E_SHELL`. Every value
/// interpolated into `script` must already be quoted by the caller. `local`
/// on a hub with `hub.local_host=false` is `E_NOTFOUND`, before any spawn.
pub async fn run_shell(
    exec: &dyn SshExec,
    host: &str,
    script: &str,
    timeout: Duration,
) -> Result<Output, IpcError> {
    if host == "local" {
        crate::service::hub::ensure_local_allowed(host)?;
        return run_local_shell(script, SshClient::default_wall_clock(timeout)).await;
    }
    exec.run(
        host,
        &["bash", "-lc", &crate::shell::quote(script)],
        timeout,
    )
    .await
}

/// [`run_shell`], with ssh's own exit 255 on a remote host as the `E_SSH`
/// it is ([`host_unreached`]): for a caller that otherwise words every
/// non-zero exit under its own code (`E_REPO`, `E_SHELL`), so an unreached
/// host read "git failed" or "rewind failed" with ssh's raw line (review
/// w18-4). Not for a caller that reads 255 itself.
pub async fn run_shell_reached(
    exec: &dyn SshExec,
    host: &str,
    script: &str,
    timeout: Duration,
) -> Result<Output, IpcError> {
    let out = run_shell(exec, host, script, timeout).await?;
    if host != "local" {
        if let Some(e) = host_unreached(host, &out) {
            return Err(e);
        }
    }
    Ok(out)
}

/// The LAST non-empty line of a script's stdout, trimmed. [`run_shell`]
/// runs `bash -lc`, so whatever the login profile prints (a banner, an
/// MOTD) lands ahead of the script's own output; a script that answers with
/// one line (a path, a word) is read with this, never with the whole
/// stdout (review w15-3). Empty when it printed nothing.
pub fn last_line(stdout: &[u8]) -> String {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// [`run_shell`] with an explicit wall clock, for scripts that legitimately
/// outlive a reasonable connect budget (see [`SshExec::run_bounded`]).
pub async fn run_shell_bounded(
    exec: &dyn SshExec,
    host: &str,
    script: &str,
    connect_timeout: Duration,
    wall_clock: Duration,
) -> Result<Output, IpcError> {
    if host == "local" {
        crate::service::hub::ensure_local_allowed(host)?;
        return run_local_shell(script, wall_clock).await;
    }
    exec.run_bounded(
        host,
        &["bash", "-lc", &crate::shell::quote(script)],
        connect_timeout,
        wall_clock,
    )
    .await
}

async fn run_local_shell(script: &str, wall_clock: Duration) -> Result<Output, IpcError> {
    let child = crate::proc::command("bash")
        .args(["-lc", script])
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(wall_clock, child).await {
        Ok(res) => res.map_err(|e| IpcError::new(codes::E_SHELL, format!("spawn bash: {e}"))),
        Err(_) => Err(IpcError::new(
            codes::E_TIMEOUT,
            format!("local script exceeded {}s", wall_clock.as_secs()),
        )),
    }
}

/// The `local` arm of [`SshClient::run_with_stdin`]: `args` space-joined
/// and handed to `bash -c`, which re-tokenises them exactly as sshd's login
/// shell would (so a caller's `bash -lc '<quoted script>'` runs the same
/// script here), `stdin` written and closed from a writer task, both output
/// pipes drained under `max_output`, and the child killed and reaped when
/// `wall_clock` elapses (`E_SSH_TIMEOUT`, the bound every `SshExec` reports).
async fn run_local_with_stdin(
    args: &[&str],
    stdin: Vec<u8>,
    wall_clock: Duration,
    max_output: usize,
) -> Result<Output, IpcError> {
    let host = crate::service::projects::LOCAL_HOST;
    let mut child = crate::proc::command("bash")
        .arg("-c")
        .arg(args.join(" "))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| IpcError::new(codes::E_SHELL, format!("spawn bash: {e}")))?;
    let stdout_task = tokio::spawn(read_capped(child.stdout.take(), Some(max_output)));
    let stderr_task = tokio::spawn(read_capped(child.stderr.take(), Some(max_output)));
    if let Some(mut pipe) = child.stdin.take() {
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _ = pipe.write_all(&stdin).await;
            let _ = pipe.shutdown().await;
        });
    }
    tokio::select! {
        biased;
        _ = tokio::time::sleep(wall_clock) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            Err(wall_clock_error(host, wall_clock, false))
        }
        status = child.wait() => {
            let status = status
                .map_err(|e| IpcError::new(codes::E_SHELL, format!("wait bash: {e}")))?;
            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            Ok(Output { status, stdout, stderr })
        }
    }
}

/// The transport the service layer talks to a host through. `SshClient` is
/// the production implementation (ControlMaster-multiplexed `ssh`);
/// tests use `LocalExec` (the same argv through a local `bash -c`) and a
/// scripted `FakeSsh`, which records every call and answers from canned
/// replies. Services take `&dyn SshExec` so all three are interchangeable.
///
/// The remote command an upload pipes the file into: stdin to a temp file
/// in the target's own directory, then `mv` over the target, so an
/// interrupted upload never leaves a torn file where a whole one was
/// expected (a transcript, review r18 M5); the temp file is removed when
/// either step fails. Run as `sh -c '<script>'`, one word for the remote
/// login shell whatever shell that is; every value is `shell::quote`d.
/// The temp file must hold `len` bytes before the rename (review w66-1): a
/// transfer cut short (ssh killed at its wall clock, a dropped link) ends
/// `cat` with EOF and status 0, and a truncated file replaced a whole one.
pub(crate) fn atomic_upload_command(remote_path: &str, len: u64) -> String {
    let script = format!(
        "f={}; t=\"$f.cf-upload.$$\"; \
         if cat > \"$t\" && [ \"$(wc -c < \"$t\" | tr -d ' ')\" = {len} ] \
            && mv -f -- \"$t\" \"$f\"; then exit 0; fi; \
         rm -f -- \"$t\"; echo \"upload incomplete or failed\" >&2; exit 1",
        crate::shell::quote(remote_path)
    );
    format!("sh -c {}", crate::shell::quote(&script))
}

/// Semantics every implementation must keep, because the callers rely on
/// them:
///
/// - `run` / `run_cancellable` return `Ok(Output)` for ANY exit status — an
///   unreachable host is ssh exiting 255 with its message on stderr, not an
///   `Err`. `Err` is reserved for spawn failures (`E_SSH`), the wall-clock
///   bound (`E_SSH_TIMEOUT`) and cancellation (`E_CANCELLED`).
/// - `args` are space-joined and re-tokenised by the remote login shell, so
///   a multi-word script must already be `shell::quote`d by the caller.
/// - `upload_file` streams the local file over stdin into a temp file beside
///   `<path>` and renames it over `<path>` ([`atomic_upload_command`]), and
///   fails with `E_UPLOAD` on a non-zero exit.
/// - `remote_home` resolves `$HOME` on the host (`E_SSH` if it cannot).
#[async_trait::async_trait]
pub trait SshExec: Send + Sync {
    async fn run(&self, host: &str, args: &[&str], timeout: Duration) -> Result<Output, IpcError>;

    /// Like `run`, but with the wall-clock bound given explicitly instead of
    /// derived as `3 × connect_timeout`. Use this when a command legitimately
    /// runs far longer than a reasonable connect budget (a large `git
    /// clone`…) but a hung or unreachable host must still fail fast on the
    /// connect step: pass a short `connect_timeout` and the real deadline as
    /// `wall_clock`.
    async fn run_bounded(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
    ) -> Result<Output, IpcError>;

    /// `run_bounded` with stdout and stderr each capped at `max_output`
    /// bytes. The default truncates after the fact (fine for the test
    /// transports); `SshClient` overrides it to bound memory while reading.
    async fn run_bounded_capped(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
        max_output: usize,
    ) -> Result<Output, IpcError> {
        let mut out = self
            .run_bounded(host, args, connect_timeout, wall_clock)
            .await?;
        out.stdout.truncate(max_output);
        out.stderr.truncate(max_output);
        Ok(out)
    }

    async fn run_cancellable(
        &self,
        host: &str,
        args: &[&str],
        timeout: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError>;

    /// See the inherent `SshClient::run_bounded_cancellable`.
    async fn run_bounded_cancellable(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError>;

    async fn upload_file(
        &self,
        host: &str,
        local_path: &Path,
        remote_path: &str,
        timeout: Duration,
    ) -> Result<(), IpcError>;

    async fn remote_home(&self, host: &str) -> Result<String, IpcError>;

    /// `run_bounded_capped` with `stdin` fed to the remote command (work
    /// graph M6: a tracker request body, or a token for a `curl` header,
    /// which must never be in argv). The bytes are written once and the
    /// pipe closed. The default refuses (`E_UNSUPPORTED`): only transports
    /// that can pipe stdin opt in — `SshClient`, `LocalExec`, `FakeSsh` and
    /// `AgentTransport` do.
    async fn run_with_stdin(
        &self,
        host: &str,
        args: &[&str],
        stdin: Vec<u8>,
        connect_timeout: Duration,
        wall_clock: Duration,
        max_output: usize,
    ) -> Result<Output, IpcError> {
        let _ = (args, stdin, connect_timeout, wall_clock, max_output);
        Err(IpcError::new(
            codes::E_UNSUPPORTED,
            format!("{host}: this transport cannot pipe stdin to a command"),
        ))
    }

    /// The host's resolved toolchain (login `PATH`, `$HOME`, absolute
    /// `tmux`/`claude`), or `None` when it either hasn't been resolved yet
    /// or resolution failed. Default `None` keeps every existing
    /// `FakeSsh`-driven test on the `bash -lc` shape; `SshClient` overrides
    /// this with the cached resolve, and `FakeSsh` overrides it to return
    /// whatever `set_toolchain` stored.
    async fn toolchain(&self, _host: &str) -> Option<HostToolchain> {
        None
    }
}

// The inherent methods stay (so `Arc<SshClient>` callers in `commands/`,
// `mcp/` and `pty.rs` need no trait import); the trait impl just forwards.
#[async_trait::async_trait]
impl SshExec for SshClient {
    async fn run(&self, host: &str, args: &[&str], timeout: Duration) -> Result<Output, IpcError> {
        SshClient::run(self, host, args, timeout).await
    }

    async fn run_bounded(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
    ) -> Result<Output, IpcError> {
        SshClient::run_bounded(self, host, args, connect_timeout, wall_clock).await
    }

    async fn run_bounded_capped(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
        max_output: usize,
    ) -> Result<Output, IpcError> {
        SshClient::run_bounded_capped(self, host, args, connect_timeout, wall_clock, max_output)
            .await
    }

    async fn run_cancellable(
        &self,
        host: &str,
        args: &[&str],
        timeout: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError> {
        SshClient::run_cancellable(self, host, args, timeout, token).await
    }

    async fn run_bounded_cancellable(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError> {
        SshClient::run_bounded_cancellable(self, host, args, connect_timeout, wall_clock, token)
            .await
    }

    async fn upload_file(
        &self,
        host: &str,
        local_path: &Path,
        remote_path: &str,
        timeout: Duration,
    ) -> Result<(), IpcError> {
        SshClient::upload_file(self, host, local_path, remote_path, timeout).await
    }

    async fn remote_home(&self, host: &str) -> Result<String, IpcError> {
        SshClient::remote_home(self, host).await
    }

    async fn run_with_stdin(
        &self,
        host: &str,
        args: &[&str],
        stdin: Vec<u8>,
        connect_timeout: Duration,
        wall_clock: Duration,
        max_output: usize,
    ) -> Result<Output, IpcError> {
        SshClient::run_with_stdin(
            self,
            host,
            args,
            stdin,
            connect_timeout,
            wall_clock,
            max_output,
        )
        .await
    }

    async fn toolchain(&self, host: &str) -> Option<HostToolchain> {
        SshClient::toolchain(self, host).await
    }
}

/// `Arc<T>` forwards to `T`, so a `&Arc<SshClient>` (the Tauri state and the
/// MCP `FleetTools` field) unsizes straight to `&dyn SshExec` at the call
/// boundary, and an `Arc<dyn SshExec>` is itself an `SshExec`.
#[async_trait::async_trait]
impl<T: SshExec + ?Sized> SshExec for Arc<T> {
    async fn run(&self, host: &str, args: &[&str], timeout: Duration) -> Result<Output, IpcError> {
        (**self).run(host, args, timeout).await
    }

    async fn run_bounded(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
    ) -> Result<Output, IpcError> {
        (**self)
            .run_bounded(host, args, connect_timeout, wall_clock)
            .await
    }

    async fn run_bounded_capped(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
        max_output: usize,
    ) -> Result<Output, IpcError> {
        (**self)
            .run_bounded_capped(host, args, connect_timeout, wall_clock, max_output)
            .await
    }

    async fn run_cancellable(
        &self,
        host: &str,
        args: &[&str],
        timeout: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError> {
        (**self).run_cancellable(host, args, timeout, token).await
    }

    async fn run_bounded_cancellable(
        &self,
        host: &str,
        args: &[&str],
        connect_timeout: Duration,
        wall_clock: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError> {
        (**self)
            .run_bounded_cancellable(host, args, connect_timeout, wall_clock, token)
            .await
    }

    async fn upload_file(
        &self,
        host: &str,
        local_path: &Path,
        remote_path: &str,
        timeout: Duration,
    ) -> Result<(), IpcError> {
        (**self)
            .upload_file(host, local_path, remote_path, timeout)
            .await
    }

    async fn run_with_stdin(
        &self,
        host: &str,
        args: &[&str],
        stdin: Vec<u8>,
        connect_timeout: Duration,
        wall_clock: Duration,
        max_output: usize,
    ) -> Result<Output, IpcError> {
        (**self)
            .run_with_stdin(host, args, stdin, connect_timeout, wall_clock, max_output)
            .await
    }

    async fn remote_home(&self, host: &str) -> Result<String, IpcError> {
        (**self).remote_home(host).await
    }

    async fn toolchain(&self, host: &str) -> Option<HostToolchain> {
        (**self).toolchain(host).await
    }
}

/// Parse a `printenv HOME` round-trip into the home directory. Shared by
/// every `SshExec` implementation so they agree on the error shape.
pub(crate) fn home_from_output(host: &str, out: &Output) -> Result<String, IpcError> {
    if !out.status.success() {
        if let Some(e) = host_unreached(host, out) {
            return Err(e);
        }
        return Err(IpcError::new(
            codes::E_SSH,
            format!(
                "couldn't read $HOME on {host}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    // The LAST line: the command runs through the remote user's shell, and
    // a `~/.bashrc` that echoes before its interactivity guard prints ahead
    // of it. The answer is cached for the app's lifetime and every remote
    // project path is built on it, so anything but an absolute path is
    // refused rather than cached.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let home = stdout
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or_default()
        .to_string();
    // The host answered: these two are what it said, not a connection that
    // failed. `E_SHELL`, so no client words them "couldn't reach the host"
    // and nothing counts them as a transport failure (review w18-7).
    if home.is_empty() {
        return Err(IpcError::new(
            codes::E_SHELL,
            format!("remote $HOME on {host} is empty"),
        ));
    }
    if !home.starts_with('/') {
        return Err(IpcError::new(
            codes::E_SHELL,
            format!("remote $HOME on {host} is not an absolute path: {home:?}"),
        ));
    }
    Ok(home)
}

/// The `E_SSH_TIMEOUT` every `SshExec` returns when a command outlives its
/// wall clock. `reset` records whether the ControlMaster was torn down.
pub(crate) fn wall_clock_error(host: &str, wall_clock: Duration, reset: bool) -> IpcError {
    IpcError::new(
        codes::E_SSH_TIMEOUT,
        format!(
            "ssh {host}: command exceeded {}s wall clock{}",
            wall_clock.as_secs(),
            if reset { "; connection reset" } else { "" }
        ),
    )
}

/// One held connection slot without multiplexing (see
/// [`SshClient::connection_slot`]): released when dropped.
struct ConnectionSlot {
    _long: Option<tokio::sync::OwnedSemaphorePermit>,
    _conn: tokio::sync::OwnedSemaphorePermit,
}

/// `SshExec` over the local machine: the argv is space-joined exactly as ssh
/// would join it and handed to `bash -c`, so the same re-tokenisation the
/// remote login shell performs happens here too (a script that is not
/// `quote`d breaks identically on both). `upload_file` is
/// [`atomic_upload_command`] fed from the local file. No ControlMaster, no
/// keepalives — the only failure modes are a missing `bash`, a non-zero exit, and the wall clock.
///
/// Used by the opt-in `tmux_roundtrip` integration test to drive the real
/// `RemoteTmux` command builder against a private local tmux server.
///
/// Test-only on purpose: production `local` commands go through `LocalTmux`,
/// which execs tmux with a plain argv and never involves a shell. Routing
/// them through `bash -c` would widen the shell-injection surface.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct LocalExec {
    /// Extra environment for every spawned `bash` (e.g. `TMUX_TMPDIR` to
    /// point tmux at a private server).
    env: Vec<(String, String)>,
    /// Variables removed from every spawned `bash` (e.g. `TMUX`, which
    /// would otherwise make tmux target the server this process runs in).
    env_remove: Vec<String>,
}

#[cfg(test)]
impl LocalExec {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_string(), value.to_string()));
        self
    }

    pub fn without_env(mut self, key: &str) -> Self {
        self.env_remove.push(key.to_string());
        self
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut cmd = crate::proc::command("bash");
        cmd.arg("-c").arg(args.join(" "));
        for k in &self.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }

    async fn bounded(
        &self,
        host: &str,
        mut cmd: tokio::process::Command,
        wall_clock: Duration,
        token: Option<CancellationToken>,
        spawn_code: &str,
    ) -> Result<Output, IpcError> {
        // Same shape as `SshClient::run_child`: drain the pipes off to the
        // side, race exit / wall clock / cancel, and kill + reap on the two
        // early exits so no zombie is left behind.
        let mut child = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| IpcError::new(spawn_code, format!("bash spawn ({host}): {e}")))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut s) = stdout {
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf).await;
            }
            buf
        });
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr {
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf).await;
            }
            buf
        });
        let cancelled = async {
            match token {
                Some(t) => t.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let kill_and_reap = |mut child: tokio::process::Child| async move {
            let _ = child.start_kill();
            let _ = child.wait().await;
        };
        tokio::select! {
            biased;
            _ = cancelled => {
                kill_and_reap(child).await;
                stdout_task.abort();
                stderr_task.abort();
                Err(IpcError::new(codes::E_CANCELLED, format!("ssh {host} cancelled")))
            }
            _ = tokio::time::sleep(wall_clock) => {
                kill_and_reap(child).await;
                stdout_task.abort();
                stderr_task.abort();
                Err(wall_clock_error(host, wall_clock, false))
            }
            status = child.wait() => {
                let status = status
                    .map_err(|e| IpcError::new(spawn_code, format!("bash wait ({host}): {e}")))?;
                let stdout = stdout_task.await.unwrap_or_default();
                let stderr = stderr_task.await.unwrap_or_default();
                Ok(Output { status, stdout, stderr })
            }
        }
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl SshExec for LocalExec {
    async fn run(&self, host: &str, args: &[&str], timeout: Duration) -> Result<Output, IpcError> {
        let cmd = self.command(args);
        self.bounded(
            host,
            cmd,
            SshClient::default_wall_clock(timeout),
            None,
            "E_SSH",
        )
        .await
    }

    async fn run_bounded(
        &self,
        host: &str,
        args: &[&str],
        _connect_timeout: Duration,
        wall_clock: Duration,
    ) -> Result<Output, IpcError> {
        let cmd = self.command(args);
        self.bounded(host, cmd, wall_clock, None, "E_SSH").await
    }

    async fn run_cancellable(
        &self,
        host: &str,
        args: &[&str],
        timeout: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError> {
        let cmd = self.command(args);
        self.bounded(
            host,
            cmd,
            SshClient::default_wall_clock(timeout),
            Some(token),
            "E_SSH",
        )
        .await
    }

    async fn run_bounded_cancellable(
        &self,
        host: &str,
        args: &[&str],
        _connect_timeout: Duration,
        wall_clock: Duration,
        token: CancellationToken,
    ) -> Result<Output, IpcError> {
        let cmd = self.command(args);
        self.bounded(host, cmd, wall_clock, Some(token), "E_SSH")
            .await
    }

    async fn upload_file(
        &self,
        host: &str,
        local_path: &Path,
        remote_path: &str,
        _timeout: Duration,
    ) -> Result<(), IpcError> {
        let file = std::fs::File::open(local_path).map_err(|e| {
            IpcError::new(
                codes::E_UPLOAD,
                format!("open {}: {e}", local_path.display()),
            )
        })?;
        let len = file.metadata().map(|m| m.len()).map_err(|e| {
            IpcError::new(
                codes::E_UPLOAD,
                format!("stat {}: {e}", local_path.display()),
            )
        })?;
        let remote_cmd = atomic_upload_command(remote_path, len);
        let mut cmd = self.command(&[remote_cmd.as_str()]);
        cmd.stdin(std::process::Stdio::from(file));
        let out = self
            .bounded(host, cmd, UPLOAD_WALL_CLOCK, None, "E_UPLOAD")
            .await?;
        if !out.status.success() {
            // ssh's own 255: the host was not reached (review w18-4).
            if let Some(e) = host_unreached(host, &out) {
                return Err(e);
            }
            return Err(IpcError::new(
                codes::E_UPLOAD,
                format!(
                    "upload to {host} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
        Ok(())
    }

    async fn remote_home(&self, host: &str) -> Result<String, IpcError> {
        let out = self
            .run(host, &["printenv", "HOME"], Duration::from_secs(5))
            .await?;
        home_from_output(host, &out)
    }
}

/// `SshExec` contract: ssh exiting 255 is a transport failure (the host was
/// never reached, a refused or timed-out connect, a failed login, or the
/// connection dropped) and comes back as `Ok(Output)`, not `Err`. That
/// outcome as the error it is, `E_SSH` carrying ssh's own stderr, so the UI
/// shows "couldn't reach the host" rather than ssh's raw line under a tmux
/// code; `None` for any other exit. Only for a REMOTE run: a local script
/// may exit 255 itself.
///
/// `E_SSH_TIMEOUT` ("it may have gone through", review w23-1) only when ssh
/// says a session it had made dropped ("Connection to h closed by remote
/// host.", a ServerAlive timeout, a broken pipe:
/// [`crate::ssh_diag::classify::dropped_after_connect`]) and names no
/// connect failure. Every other 255 (a refused or timed-out connect, a
/// failed login, a bad ssh config, no common host-key algorithm) is
/// `E_SSH`: nothing ran, and callers retry (reviews w42-1, w48-1).
pub fn host_unreached(host: &str, out: &Output) -> Option<IpcError> {
    (out.status.code() == Some(255)).then(|| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // One line, as the host's probe words the same failure: the kind
        // and ssh's last line, never the `@@@` banner a changed host key
        // opens with nor a login banner (review w06-3).
        let why = crate::ssh_diag::failure_line(out.status.code(), &stderr)
            .unwrap_or_else(|| stderr.trim().to_string());
        if crate::ssh_diag::classify::connect_failure_kind(&stderr).is_none()
            && crate::ssh_diag::classify::dropped_after_connect(&stderr)
        {
            IpcError::new(
                codes::E_SSH_TIMEOUT,
                format!("the connection to {host} dropped; the command may have run: {why}"),
            )
        } else {
            IpcError::new(codes::E_SSH, format!("ssh to {host} failed: {why}"))
        }
    })
}

/// ssh exiting 255 because its ControlMaster died under it (laptop sleep,
/// roaming, the remote sshd restarting) — as opposed to 255 because the host
/// is down. The former deserves a fresh master and one more try.
pub(crate) fn is_mux_failure(out: &Output) -> bool {
    out.status.code() == Some(255)
        && crate::ssh_diag::classify::mentions_mux_failure(&String::from_utf8_lossy(&out.stderr))
}

/// The text of a failed `ssh` spawn. A missing binary gets the fix in the
/// message itself, because on Windows that is the likely cause and the
/// remedy is a Settings switch rather than a package manager.
fn spawn_error_message(host: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        let fix = if cfg!(windows) {
            "install the OpenSSH Client (Settings → System → Optional features)"
        } else {
            "install OpenSSH and make sure `ssh` is on PATH"
        };
        return format!("ssh spawn {host}: `ssh` was not found — {fix}");
    }
    format!("ssh spawn {host}: {e}")
}

/// The longest socket path OpenSSH can bind, less the `.` and 16 random
/// characters a master first listens on: `sun_path` is 104 bytes on macOS
/// (108 on Linux), one of them the NUL.
const MAX_CONTROL_PATH: usize = 104 - 1 - 17;

/// `dir/cm-<host><suffix>.sock`, or `dir/cm-<hash><suffix>.sock` when that
/// would not fit a Unix socket path (r18-W4): a long alias from
/// `~/.ssh/config` otherwise fails every ssh call with exit 255. The hash is
/// of the alias, so the name stays the same from call to call.
fn control_socket(dir: &Path, host: &str, suffix: &str) -> PathBuf {
    let plain = dir.join(format!("cm-{host}{suffix}.sock"));
    if plain.as_os_str().len() <= MAX_CONTROL_PATH {
        return plain;
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(host.as_bytes());
    let short: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    dir.join(format!("cm-{short}{suffix}.sock"))
}

fn cache_dir() -> PathBuf {
    crate::home::cache_dir()
}

/// Whether `dir` may hold ControlMaster sockets: a real directory (not a
/// symlink), owned by this user, with no group or other permission bits.
///
/// `control_path` creates and `chmod`s it best-effort and ignores failure,
/// so it says nothing about a directory someone else made first — and with
/// `HOME` unset the cache falls back to the shared temp dir
/// (`/tmp/claude-fleet`). Another user who pre-created that, with a
/// `cm-<host>.sock` of their own in it, would have every command (and every
/// secret streamed over stdin) handed to their socket by `ControlMaster=auto`.
pub fn control_dir_is_private(dir: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(dir) {
            Ok(m) => {
                // SAFETY: geteuid has no preconditions and cannot fail.
                let me = unsafe { libc::geteuid() };
                m.is_dir() && m.uid() == me && m.mode() & 0o077 == 0
            }
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review w23-4: `run_shell_reached` turns an unreached remote host
    /// into `E_SSH`, a dropped session into `E_SSH_TIMEOUT`, and leaves a
    /// local script's own 255 alone.
    #[tokio::test]
    async fn run_shell_reached_words_ssh_failures_and_spares_local() {
        use crate::ssh_fake::{FakeSsh, Match, Reply};
        let fake = FakeSsh::new();
        fake.unreachable("h1");
        let e = run_shell_reached(&fake, "h1", "true", Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_SSH, "{}", e.message);
        fake.on_host(
            "h2",
            Match::Any,
            Reply::fail(255, "Connection to h2 closed by remote host.\n"),
        );
        let e = run_shell_reached(&fake, "h2", "true", Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_SSH_TIMEOUT, "{}", e.message);
        // `local` runs a real `bash -lc`, not the fake; on Windows that is
        // whatever shell the runner has, so its exit code is not ours to pin.
        #[cfg(unix)]
        {
            let out = run_shell_reached(&fake, "local", "exit 255", Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(out.status.code(), Some(255));
        }
    }

    /// Review w06-3: a changed host key reads as one line naming the kind,
    /// as the host's probe words it, not as ssh's `@@@` banner.
    #[cfg(unix)]
    #[test]
    fn an_unreached_host_is_named_in_one_line() {
        use std::os::unix::process::ExitStatusExt;
        let out = |stderr: &str| Output {
            status: std::process::ExitStatus::from_raw(255 << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        let e = host_unreached(
            "mac",
            &out("@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                  @ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\n\
                  @@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                  Host key verification failed.\n"),
        )
        .unwrap();
        assert_eq!(e.code, codes::E_SSH);
        assert_eq!(
            e.message,
            "ssh to mac failed: host key CHANGED since it was recorded: Host key verification failed."
        );
        // The connect line a person reads is kept.
        let e = host_unreached(
            "mac",
            &out("ssh: connect to host 10.0.0.9 port 22: No route to host\n"),
        )
        .unwrap();
        assert!(e.message.contains("No route to host"), "{}", e.message);
        assert_eq!(e.code, codes::E_SSH);
        // Review w23-1: a session that dropped after the command started
        // may have run it.
        let e = host_unreached("mac", &out("Connection to mac closed by remote host.\n")).unwrap();
        assert_eq!(e.code, codes::E_SSH_TIMEOUT, "{}", e.message);
        assert!(codes::may_have_run(&e.code));
        for dropped in [
            "Timeout, server mac not responding.",
            "client_loop: send disconnect: Broken pipe",
            "packet_write_wait: Connection to 10.0.0.9 port 22: Broken pipe",
            "Read from remote host mac: Connection reset by peer",
        ] {
            let e = host_unreached("mac", &out(dropped)).unwrap();
            assert_eq!(e.code, codes::E_SSH_TIMEOUT, "{dropped}");
        }
        // Reviews w42-1, w48-1: ssh never got in, so nothing ran.
        for nothing_ran in [
            "Connection timed out during banner exchange",
            "Connection timed out during banner exchange\nConnection to 10.0.0.9 port 22 timed out",
            "Received disconnect from 10.0.0.5 port 22:2: Too many authentication failures",
            "Bad owner or permissions on /home/u/.ssh/config",
            "/home/u/.ssh/config: line 3: Bad configuration option: foo",
            "Unable to negotiate with 10.0.0.5 port 22: no matching host key type found. \
             Their offer: ssh-rsa",
            "/bin/sh: 1: exec: nc: not found",
            "Connection reset by 10.0.0.5 port 22",
        ] {
            let e = host_unreached("mac", &out(nothing_ran)).unwrap();
            assert_eq!(e.code, codes::E_SSH, "{nothing_ran}");
        }
        assert!(host_unreached(
            "mac",
            &Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: Vec::new(),
                stderr: Vec::new(),
            }
        )
        .is_none());
    }

    /// Review w66-1: a transfer cut short is not renamed over the target;
    /// a whole one is.
    #[test]
    fn an_upload_lands_only_when_every_byte_came() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("t.jsonl");
        std::fs::write(&target, "whole old").unwrap();
        let run = |body: &str, len: u64| {
            use std::io::Write as _;
            let cmd = atomic_upload_command(&target.to_string_lossy(), len);
            let mut child = crate::proc::std_command("sh")
                .args(["-c", &cmd])
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(body.as_bytes())
                .unwrap();
            child.wait().unwrap().success()
        };
        assert!(!run("trunc", 10));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "whole old");
        assert!(!dir
            .path()
            .read_dir()
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains("cf-upload")));
        assert!(run("0123456789", 10));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "0123456789");
    }

    #[test]
    fn last_line_skips_a_login_banner() {
        assert_eq!(last_line(b"Welcome to box\n\n/home/u/wt\n\n"), "/home/u/wt");
        assert_eq!(last_line(b"MERGED"), "MERGED");
        assert_eq!(last_line(b"\n \n"), "");
    }

    /// Review r18 M5: an upload lands whole or not at all. A read that fails
    /// part way (a directory as the "file") leaves the old target in place
    /// and no temp file beside it; a good one replaces the target.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_upload_replaces_the_target_whole_or_leaves_it_alone() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("it's a.jsonl");
        std::fs::write(&target, "old\n").unwrap();
        let exec = LocalExec::default();
        let remote = target.to_string_lossy().to_string();

        let err = exec
            .upload_file("h", dir.path(), &remote, Duration::from_secs(10))
            .await
            .expect_err("reading a directory fails part way");
        assert_eq!(err.code, codes::E_UPLOAD);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old\n");
        let names = |d: &Path| -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            v.sort();
            v
        };
        assert_eq!(
            names(dir.path()),
            vec!["it's a.jsonl".to_string()],
            "no temp left"
        );

        let src = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(src.path(), "new\n").unwrap();
        exec.upload_file("h", src.path(), &remote, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new\n");
        assert_eq!(names(dir.path()), vec!["it's a.jsonl".to_string()]);
    }

    /// Only a directory of this user's own, closed to everyone else, holds
    /// ControlMaster sockets.
    #[cfg(unix)]
    #[test]
    fn a_control_dir_must_be_private_to_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("claude-fleet");
        assert!(!control_dir_is_private(&dir), "missing");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(control_dir_is_private(&dir));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!control_dir_is_private(&dir), "world-writable");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(!control_dir_is_private(&link), "a symlink");
    }

    #[test]
    fn home_is_the_last_line_and_must_be_absolute() {
        let out = |stdout: &str| Output {
            status: crate::agent::transport::exit_status(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        // A `~/.bashrc` that echoes ahead of the answer.
        assert_eq!(
            home_from_output("h", &out("Loading env\n/home/u\n")).unwrap(),
            "/home/u"
        );
        assert_eq!(
            home_from_output("h", &out("/home/u\n\n")).unwrap(),
            "/home/u"
        );
        let e = home_from_output("h", &out("garbage\n")).unwrap_err();
        assert_eq!(e.code, codes::E_SHELL, "the host answered (w18-7)");
        assert!(home_from_output("h", &out("  \n")).is_err());
    }

    /// r18-W4: a long alias still gets a socket path a Unix socket can bind,
    /// the same one every call, distinct for the terminal.
    #[test]
    fn a_long_alias_gets_a_control_path_that_fits_a_socket() {
        let dir = Path::new("/Users/martinjanci/Library/Caches/claude-fleet");
        let host = "ip-172-31-45-123.eu-central-1.compute.internal";
        let p = control_socket(dir, host, "");
        let tty = control_socket(dir, host, "-tty");
        assert!(p.as_os_str().len() <= MAX_CONTROL_PATH, "{}", p.display());
        assert!(
            tty.as_os_str().len() <= MAX_CONTROL_PATH,
            "{}",
            tty.display()
        );
        assert_ne!(p, tty);
        assert_eq!(p, control_socket(dir, host, ""));
        assert_ne!(
            p,
            control_socket(dir, "ip-172-31-45-124.eu-central-1.compute.internal", "")
        );
        assert!(control_socket(dir, "mercury", "").ends_with("cm-mercury.sock"));
    }

    #[test]
    fn control_path_lives_under_cache_dir() {
        let c = SshClient::new();
        let p = c.control_path("mefistos");
        assert!(p.ends_with("cm-mefistos.sock"));
        assert!(
            p.to_string_lossy().contains("claude-fleet"),
            "expected path under cache dir, got: {}",
            p.display()
        );
    }

    #[test]
    fn shutdown_when_no_hosts_seen_is_noop() {
        let c = SshClient::new();
        c.shutdown_all(); // must not panic when no host has been touched
    }

    #[test]
    fn pty_mux_opts_use_their_own_socket_and_a_gentler_keepalive() {
        let c = SshClient::new_with_mux(true);
        let opts = c.mux_opts_for_pty("h", Duration::from_secs(5)).join(" ");
        assert!(
            opts.contains("ControlPath=") && opts.contains("cm-h-tty.sock"),
            "{opts}"
        );
        assert!(
            opts.contains("ServerAliveInterval=15") && opts.contains("ServerAliveCountMax=3"),
            "{opts}"
        );
        assert!(
            opts.contains("ControlMaster=auto") && opts.contains("ConnectTimeout=5"),
            "{opts}"
        );
        // A person is at this terminal: ssh must be able to ASK about a host
        // key this machine has not recorded, which `BatchMode=yes` turns into
        // a bare "Host key verification failed.". Nothing may relax the check
        // itself.
        assert!(!opts.contains("BatchMode"), "{opts}");
        assert!(!opts.contains("StrictHostKeyChecking"), "{opts}");
        assert!(
            c.mux_opts_for_pty("h", Duration::from_secs(5))
                .chunks(2)
                .all(|p| p[0] == "-o" && p.len() == 2),
            "still -o/value pairs: {opts}"
        );
        let probe = c.mux_opts("h", Duration::from_secs(5)).join(" ");
        assert!(
            probe.contains("ServerAliveInterval=5") && probe.contains("cm-h.sock"),
            "the probe master is unchanged: {probe}"
        );
        // w20-4: neither inherits the config block's forwards or remote
        // command; only the probe refuses a TTY (the attach passes `-tt`).
        for o in [&opts, &probe] {
            assert!(
                o.contains("-o ClearAllForwardings=yes") && o.contains("-o RemoteCommand=none"),
                "{o}"
            );
        }
        assert!(probe.contains("-o RequestTTY=no"), "{probe}");
        assert!(!opts.contains("RequestTTY"), "{opts}");
        assert_eq!(
            opts.split(' ').count() % 2,
            0,
            "still -o/value pairs: {opts}"
        );
    }

    #[test]
    fn mux_opts_carry_controlmaster_auto_and_persist() {
        let c = SshClient::new_with_mux(true);
        let opts = c.mux_opts("h", Duration::from_secs(5));
        assert!(opts.iter().any(|o| o == "ControlMaster=auto"));
        assert!(opts.iter().any(|o| o == "ControlPersist=10m"));
        assert!(opts.iter().any(|o| o == "ConnectTimeout=5"));
        // Keepalives bound a wedged multiplexed session — `ConnectTimeout`
        // only covers the initial connect of a fresh master, not a later
        // attach onto an existing one.
        assert!(opts.iter().any(|o| o == "ServerAliveInterval=5"));
        assert!(opts.iter().any(|o| o == "ServerAliveCountMax=2"));
    }

    #[test]
    fn a_missing_ssh_binary_says_how_to_install_it() {
        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "program not found");
        let m = spawn_error_message("h", &missing);
        assert!(m.starts_with("ssh spawn h: `ssh` was not found"), "{m}");
        assert!(
            m.contains(if cfg!(windows) {
                "OpenSSH Client"
            } else {
                "on PATH"
            }),
            "{m}"
        );
        let other = std::io::Error::other("boom");
        assert_eq!(spawn_error_message("h", &other), "ssh spawn h: boom");
    }

    /// A WSL host runs through wsl.exe with the same words under `sh -c`;
    /// anything else is `ssh <opts> -- <host> <args>` with this client's
    /// binary.
    #[test]
    fn remote_command_routes_a_wsl_host_through_wsl_exe() {
        let _table = crate::wsl::TEST_TABLE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::wsl::set_for_tests(vec![("wsl-ubuntu".into(), "Ubuntu".into())]);
        let c = SshClient::new_with_mux(false);
        let opts = vec!["-o".to_string(), "BatchMode=yes".to_string()];
        let argv = |cmd: &tokio::process::Command| -> (String, Vec<String>) {
            let std = cmd.as_std();
            (
                std.get_program().to_string_lossy().into_owned(),
                std.get_args()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect(),
            )
        };

        let (prog, args) = argv(&c.remote_command("wsl-ubuntu", &opts, &["printenv", "HOME"]));
        assert!(prog.ends_with("wsl.exe"), "{prog}");
        assert_eq!(
            args,
            [
                "--distribution",
                "Ubuntu",
                "--cd",
                "~",
                "--exec",
                "sh",
                "-c",
                "printenv HOME"
            ]
        );

        let (prog, args) = argv(&c.remote_command("mefistos", &opts, &["printenv", "HOME"]));
        assert_eq!(prog, c.ssh_binary().to_string_lossy());
        assert_eq!(
            args,
            ["-o", "BatchMode=yes", "--", "mefistos", "printenv", "HOME"]
        );
        crate::wsl::set_for_tests(Vec::new());
    }

    #[test]
    fn an_override_loses_its_quotes_and_blanks_and_an_empty_one_is_ignored() {
        let o = |v: &str| ssh_override(std::ffi::OsStr::new(v));
        assert_eq!(
            o(r#" "C:\Program Files\Git\usr\bin\ssh.exe" "#),
            Some(PathBuf::from(r"C:\Program Files\Git\usr\bin\ssh.exe"))
        );
        assert_eq!(o("'/opt/ssh'"), Some(PathBuf::from("/opt/ssh")));
        assert_eq!(o("/usr/bin/ssh"), Some(PathBuf::from("/usr/bin/ssh")));
        assert_eq!(
            o(r#""/a"b""#),
            Some(PathBuf::from(r#"/a"b"#)),
            "one pair only"
        );
        assert_eq!(o("   "), None);
        assert_eq!(o(r#""""#), None);
    }

    #[test]
    fn the_ssh_binary_can_be_overridden_and_defaults_sensibly() {
        // Read-only on the environment: the override itself is exercised by
        // the doc'd env var, which a parallel test must not flip.
        let d = default_ssh_binary();
        if std::env::var_os(SSH_BINARY_ENV).is_none() {
            if cfg!(windows) {
                assert!(
                    d == Path::new("ssh") || windows_openssh().as_deref() == Some(d.as_path()),
                    "{}",
                    d.display()
                );
            } else {
                assert_eq!(d, PathBuf::from("ssh"));
            }
        }
        assert_eq!(SshClient::new().ssh_binary(), d.as_path());
    }

    #[test]
    fn the_default_client_multiplexes_only_where_ssh_can() {
        assert_eq!(SshClient::new().multiplexes(), cfg!(unix));
        assert!(SshClient::new_with_mux(true).multiplexes());
        assert!(!SshClient::new_with_mux(false).multiplexes());
    }

    /// Windows: no `Control*` option at all (Win32-OpenSSH has no
    /// ControlMaster), and every other option exactly as with a master.
    #[test]
    fn without_mux_the_opts_drop_only_the_control_pairs() {
        let with = SshClient::new_with_mux(true).mux_opts("h", Duration::from_secs(5));
        let without = SshClient::new_with_mux(false).mux_opts("h", Duration::from_secs(5));
        assert!(
            without.iter().all(|o| !o.starts_with("Control")),
            "{without:?}"
        );
        let rest: Vec<&String> = with
            .chunks(2)
            .filter(|p| !p[1].starts_with("Control"))
            .flatten()
            .collect();
        assert_eq!(without.iter().collect::<Vec<_>>(), rest);
        assert!(without.chunks(2).all(|p| p[0] == "-o"), "{without:?}");

        let pty = SshClient::new_with_mux(false)
            .mux_opts_for_pty("h", Duration::from_secs(5))
            .join(" ");
        assert!(!pty.contains("Control"), "{pty}");
        assert!(
            pty.contains("ServerAliveInterval=15")
                && pty.contains("ServerAliveCountMax=3")
                && pty.contains("ConnectTimeout=5"),
            "{pty}"
        );
        assert!(!pty.contains("BatchMode"), "{pty}");
    }

    #[test]
    fn default_wall_clock_is_multiple_of_connect_with_floor() {
        // Small connect budgets are floored at 30s; large ones scale ×3.
        assert_eq!(
            SshClient::default_wall_clock(Duration::from_secs(5)),
            Duration::from_secs(30)
        );
        assert_eq!(
            SshClient::default_wall_clock(Duration::from_secs(10)),
            Duration::from_secs(30)
        );
        assert_eq!(
            SshClient::default_wall_clock(Duration::from_secs(20)),
            Duration::from_secs(60)
        );
    }

    /// `sh` is always present on the Unix CI runners this suite targets; a
    /// box without it (or with a broken `sleep`) gets a clean skip rather
    /// than a spurious red.
    fn have_sh() -> bool {
        std::process::Command::new("sh")
            .args(["-c", "true"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn run_child_times_out_kills_and_returns_e_ssh_timeout() {
        // BE-1 / OPS-4 regression: a child that hangs after spawn (the
        // wedged-ControlMaster case) must come back as `E_SSH_TIMEOUT` at
        // ~the wall-clock bound, and the child must be reaped — not left
        // running or as a zombie. Drives `run_child` with a plain `sh` so no
        // ssh host is needed.
        if !have_sh() {
            eprintln!("skipping: no sh on this box");
            return;
        }
        let c = SshClient::new();
        // Echo the pid so we can assert the process is gone afterwards.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo $$; sleep 30"]);
        let start = std::time::Instant::now();
        let err = c
            .run_child(
                "fleet-test-nonexistent-host",
                cmd,
                Duration::from_millis(150),
                None,
                "E_SSH",
            )
            .await
            .expect_err("a 30s sleep under a 150ms wall clock must time out");
        let elapsed = start.elapsed();
        assert_eq!(err.code, "E_SSH_TIMEOUT", "got: {err:?}");
        assert!(
            elapsed < Duration::from_secs(10),
            "timeout arm must fire near the bound (incl. best-effort master reset), took {elapsed:?}"
        );
    }

    /// `run_with_stdin`'s lower half: the bytes reach the child's stdin and
    /// the pipe is closed (so `cat` ends), under the output cap.
    #[tokio::test]
    async fn stdin_reaches_the_child_and_is_closed() {
        if !have_sh() {
            eprintln!("skipping: no sh on this box");
            return;
        }
        let c = SshClient::new();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "cat; echo end"]);
        let out = c
            .run_child_io(
                "fleet-test-nonexistent-host",
                cmd,
                Duration::from_secs(10),
                None,
                "E_SSH",
                Some(1024),
                Some(b"secret-on-stdin\n".to_vec()),
            )
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "secret-on-stdin\nend\n"
        );
    }

    #[tokio::test]
    async fn timeout_with_other_command_in_flight_does_not_reset_master() {
        // The ControlMaster is shared with the attached PTY and every other
        // command on the host. A timeout must not tear it down while another
        // command is still multiplexed through it.
        if !have_sh() {
            eprintln!("skipping: no sh on this box");
            return;
        }
        let c = SshClient::new();
        let host = "fleet-test-nonexistent-host";
        // A long-lived "upload" on the same host.
        let c_long = c.clone();
        let long = tokio::spawn(async move {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "sleep 2"]);
            c_long
                .run_child(host, cmd, Duration::from_secs(30), None, "E_SSH")
                .await
        });
        // Let it spawn and register as in flight.
        for _ in 0..100 {
            if c.others_in_flight(host) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(c.others_in_flight(host), 1, "long command registered");

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let err = c
            .run_child(host, cmd, Duration::from_millis(100), None, "E_SSH")
            .await
            .expect_err("times out");
        assert_eq!(err.code, "E_SSH_TIMEOUT");
        assert_eq!(
            c.master_reset_count(),
            0,
            "reset skipped while another command is live on the host"
        );
        assert!(c.master_reset_counts().is_empty(), "no per-host reset");
        assert!(
            !err.message.contains("connection reset"),
            "message must not claim a reset: {}",
            err.message
        );
        long.await.unwrap().expect("long command finishes normally");
        assert_eq!(c.others_in_flight(host), 0, "guard released");
    }

    #[tokio::test]
    async fn timeout_alone_resets_master_when_check_fails() {
        // No other command in flight and no master answering `-O check`
        // (there is no socket for this fake host) ⇒ the reset path runs.
        if !have_sh() {
            eprintln!("skipping: no sh on this box");
            return;
        }
        let c = SshClient::new_with_mux(true);
        let host = "fleet-test-nonexistent-host-2";
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let err = c
            .run_child(host, cmd, Duration::from_millis(100), None, "E_SSH")
            .await
            .expect_err("times out");
        assert_eq!(err.code, "E_SSH_TIMEOUT");
        assert_eq!(c.master_reset_count(), 1, "wedged/missing master is reset");
        assert_eq!(
            c.master_reset_counts(),
            std::collections::BTreeMap::from([(host.to_string(), 1)]),
            "the reset is attributed to its host"
        );
        assert_eq!(c.others_in_flight(host), 0);
    }

    #[test]
    fn master_reset_counts_start_empty_and_sum_per_host() {
        let c = SshClient::new();
        assert_eq!(c.master_reset_count(), 0);
        assert!(c.master_reset_counts().is_empty());
        c.inner.master_resets.insert("b-host".into(), 2);
        c.inner.master_resets.insert("a-host".into(), 1);
        assert_eq!(c.master_reset_count(), 3);
        assert_eq!(
            c.master_reset_counts().into_iter().collect::<Vec<_>>(),
            [("a-host".to_string(), 1), ("b-host".to_string(), 2)],
            "ordered by alias"
        );
    }

    #[tokio::test]
    async fn run_child_returns_output_when_child_finishes_in_time() {
        if !have_sh() {
            eprintln!("skipping: no sh on this box");
            return;
        }
        let c = SshClient::new();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "printf hello; printf err >&2; exit 3"]);
        let out = c
            .run_child(
                "fleet-test-nonexistent-host",
                cmd,
                Duration::from_secs(10),
                None,
                "E_SSH",
            )
            .await
            .expect("fast child completes");
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"hello");
        assert_eq!(out.stderr, b"err");
    }

    #[tokio::test]
    async fn run_child_capped_keeps_at_most_the_cap_and_still_drains() {
        if !have_sh() {
            eprintln!("skipping: no sh on this box");
            return;
        }
        let c = SshClient::new();
        // ~1 MB on each stream; the child must still exit 0 (not block on a
        // full pipe) and only the cap is kept.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args([
            "-c",
            "i=0; while [ $i -lt 20000 ]; do echo 0123456789012345678901234567890123456789012345678; echo e012345678901234567890123456789012345678901234567 >&2; i=$((i+1)); done",
        ]);
        let out = c
            .run_child_capped(
                "fleet-test-nonexistent-host",
                cmd,
                Duration::from_secs(60),
                None,
                "E_SSH",
                Some(1000),
            )
            .await
            .expect("completes");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 1000);
        assert_eq!(out.stderr.len(), 1000);
        assert!(out.stdout.starts_with(b"0123456789"));

        // `None` keeps everything.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args([
            "-c",
            "i=0; while [ $i -lt 100 ]; do echo 123456789; i=$((i+1)); done",
        ]);
        let out = c
            .run_child_capped(
                "fleet-test-nonexistent-host",
                cmd,
                Duration::from_secs(60),
                None,
                "E_SSH",
                None,
            )
            .await
            .unwrap();
        assert_eq!(out.stdout.len(), 1000);
    }

    #[tokio::test]
    async fn run_child_cancel_wins_over_wall_clock() {
        if !have_sh() {
            eprintln!("skipping: no sh on this box");
            return;
        }
        let c = SshClient::new();
        let token = CancellationToken::new();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let t2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            t2.cancel();
        });
        let err = c
            .run_child(
                "fleet-test-nonexistent-host",
                cmd,
                Duration::from_secs(20),
                Some(token),
                "E_SSH",
            )
            .await
            .expect_err("cancelled");
        assert_eq!(err.code, "E_CANCELLED", "got: {err:?}");
    }

    #[tokio::test]
    async fn cancel_arm_kills_and_reaps_child() {
        // Replicates the cancel-arm pattern from `run_cancellable`: spawn a
        // long-running child, race a CancellationToken against `child.wait`,
        // and on cancel explicitly `start_kill` + `wait` to reap. After cancel
        // the OS must no longer report the PID as a live process.
        let token = CancellationToken::new();
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id().expect("child has pid");

        let token2 = token.clone();
        tokio::spawn(async move {
            token2.cancel();
        });

        let result: &str = tokio::select! {
            _ = token.cancelled() => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                "cancelled"
            }
            _ = child.wait() => "completed-naturally",
        };
        assert_eq!(result, "cancelled");

        // PID must now be gone (we waited, so no zombie). On Unix, `kill -0
        // <pid>` exits non-zero when the process no longer exists.
        for _ in 0..50 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                return; // success
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("child pid {pid} still alive 1s after cancel — kill+wait failed to reap");
    }

    /// Write an executable fake `ssh` into `dir` and hand back its path.
    ///
    /// Deliberately NOT `fs::write` + `set_permissions`: this is a
    /// multi-threaded test binary, and a fake written that way and exec'd
    /// immediately races every other test's `fork()` — the inherited write fd
    /// makes the exec fail with `ETXTBSY`, which is what took `main` red
    /// twice (`a_mux_failure_is_retried_only_once` reported
    /// "ssh spawn h-twice: Text file busy"). [`crate::tmux::fake_exec`] owns
    /// the fix and explains why a rename alone is not one; the probe guard it
    /// prepends runs before `body`, so a fake that counts its invocations
    /// still counts only the real ones.
    #[cfg(unix)]
    fn fake_ssh(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        use crate::tmux::fake_exec::{write_exec, PROBE_GUARD};
        write_exec(dir, "ssh", &format!("#!/bin/sh\n{PROBE_GUARD}{body}\n"))
    }

    #[test]
    fn mux_failures_are_exit_255_with_a_master_message() {
        let out = |code: i32, stderr: &str| Output {
            status: crate::agent::transport::exit_status(code),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        assert!(is_mux_failure(&out(
            255,
            "mux_client_request_session: read from master failed"
        )));
        assert!(is_mux_failure(&out(
            255,
            "Control socket connect(/x/cm.sock): Connection refused"
        )));
        assert!(is_mux_failure(&out(
            255,
            "client_loop: send disconnect: Broken pipe"
        )));
        assert!(
            !is_mux_failure(&out(
                255,
                "ssh: connect to host h port 22: No route to host"
            )),
            "a dead host is not a mux failure"
        );
        // w20-3: OpenSSH prints this text only before login (sshd at
        // `MaxStartups`, a deny rule, a host still booting). Nothing ran, no
        // master died; a retry would double the connections it is shedding.
        assert!(
            !is_mux_failure(&out(
                255,
                "kex_exchange_identification: Connection closed by remote host"
            )),
            "a refused handshake is not a mux failure"
        );
        assert!(
            !is_mux_failure(&out(
                1,
                "mux_client_request_session: read from master failed"
            )),
            "only 255"
        );
        assert!(
            !is_mux_failure(&out(255, "sort: write failed: Broken pipe")),
            "a REMOTE command's own SIGPIPE (e.g. `foo | head`) is not a mux failure"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_mux_failure_resets_the_master_and_retries_once() {
        // `-O check` answers 1 (dead) so the master is actually reset.
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("first-call-done");
        let bin = fake_ssh(
            dir.path(),
            &format!(
                "case \"$*\" in *'-O check'*) exit 1;; *'-O exit'*) exit 0;; esac\n\
             if [ ! -f '{m}' ]; then touch '{m}'; echo 'mux_client_request_session: read from master failed' >&2; exit 255; fi\n\
             echo ok",
                m = mark.display()
            ),
        );
        let c = SshClient::with_ssh_binary(bin);
        let out = c
            .run("h-retry", &["true"], Duration::from_secs(1))
            .await
            .unwrap();
        assert!(out.status.success(), "the retry answers: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
        assert_eq!(
            c.master_reset_counts().get("h-retry"),
            Some(&1),
            "the dead master was reset before the retry"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_mux_failure_on_a_live_master_retries_without_resetting() {
        // `-O check` answers 0 (alive): a mux failure on this command does
        // not mean the shared master is dead — a sibling command may be
        // mid-flight through it — so the retry must NOT reset it.
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("first-call-done");
        let bin = fake_ssh(
            dir.path(),
            &format!(
                "case \"$*\" in *'-O check'*) exit 0;; *'-O exit'*) exit 0;; esac\n\
             if [ ! -f '{m}' ]; then touch '{m}'; echo 'mux_client_request_session: read from master failed' >&2; exit 255; fi\n\
             echo ok",
                m = mark.display()
            ),
        );
        let c = SshClient::with_ssh_binary(bin);
        let out = c
            .run("h-live", &["true"], Duration::from_secs(1))
            .await
            .unwrap();
        assert!(out.status.success(), "the retry answers: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
        assert!(
            !c.master_reset_counts().contains_key("h-live"),
            "a live master must not be reset"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_mux_failure_is_retried_only_once() {
        // Always fails, and the master never answers `-O check` (dead), so
        // exactly one reset happens before the one retry — whose own
        // failure is returned as-is.
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_ssh(dir.path(), "case \"$*\" in *'-O check'*) exit 1;; *'-O exit'*) exit 0;; esac\necho 'mux_client_request_session: read from master failed' >&2; exit 255");
        let c = SshClient::with_ssh_binary(bin);
        let out = c
            .run("h-twice", &["true"], Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(255),
            "the second failure is returned, not retried again"
        );
        assert_eq!(c.master_reset_counts().get("h-twice"), Some(&1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dead_host_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("calls");
        let bin = fake_ssh(
            dir.path(),
            &format!(
                "echo x >> '{c}'; echo 'ssh: connect to host h port 22: No route to host' >&2; exit 255",
                c = count.display()
            ),
        );
        let c = SshClient::with_ssh_binary(bin);
        let out = c
            .run("h-dead", &["true"], Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(255));
        assert_eq!(
            std::fs::read_to_string(&count).unwrap().lines().count(),
            1,
            "exactly one attempt"
        );
        assert!(!c.master_reset_counts().contains_key("h-dead"));
    }

    /// Without a master, an exit 255 that reads like a dead mux is just a
    /// failed connection: one attempt, and no `-O check` / `-O exit` is ever
    /// spawned against a control socket that does not exist.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_mux_a_mux_looking_failure_is_neither_checked_nor_retried() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls");
        let bin = fake_ssh(
            dir.path(),
            &format!(
                "echo \"$*\" >> '{l}'; echo 'mux_client_request_session: read from master failed' >&2; exit 255",
                l = log.display()
            ),
        );
        let c = SshClient::with_ssh_binary_and_mux(bin, false);
        let out = c
            .run("h-nomux", &["true"], Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(255));
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.lines().count(), 1, "exactly one attempt: {calls}");
        assert!(!calls.contains("-O"), "no control request: {calls}");
        assert!(!calls.contains("Control"), "no Control option: {calls}");
        assert!(!c.master_reset_counts().contains_key("h-nomux"));
        c.shutdown_all(); // a no-op without mux
    }

    /// A slot for a call of `wall_clock`, waited for at most `wait`.
    async fn slot_within(
        c: &SshClient,
        host: &str,
        wall_clock: Duration,
        wait: Duration,
    ) -> Result<Option<ConnectionSlot>, IpcError> {
        c.connection_slot(host, wall_clock, tokio::time::Instant::now() + wait)
            .await
    }

    /// Without a master, at most [`MAX_CONNECTIONS_PER_HOST_NO_MUX`]
    /// connections run per host; the next waits (bounded), another host is
    /// not held up, and a released slot is reused. With a master there is no
    /// limit at all. A wait that runs out is `E_SSH`: nothing ran.
    #[tokio::test]
    async fn without_mux_connections_per_host_are_capped() {
        let ms = Duration::from_millis(50);
        let c = SshClient::new_with_mux(false);
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_HOST_NO_MUX {
            held.push(slot_within(&c, "h", ms, ms).await.unwrap().expect("a slot"));
        }
        let err = slot_within(&c, "h", ms, ms).await.err().expect("capped");
        assert_eq!(err.code, codes::E_SSH, "{err:?}");
        assert!(!codes::may_have_run(&err.code), "{err:?}");
        assert!(slot_within(&c, "other", ms, ms).await.unwrap().is_some());
        held.pop();
        assert!(slot_within(&c, "h", ms, ms).await.unwrap().is_some());

        let m = SshClient::new_with_mux(true);
        for _ in 0..(MAX_CONNECTIONS_PER_HOST_NO_MUX * 3) {
            assert!(slot_within(&m, "h", ms, ms).await.unwrap().is_none());
        }
    }

    /// Long calls hold at most one fewer than the cap: with that many
    /// running, a short call (the probe) still gets a slot, and another long
    /// call waits.
    #[tokio::test]
    async fn without_mux_long_calls_leave_a_slot_for_probes() {
        let ms = Duration::from_millis(50);
        let long = LONG_CALL_THRESHOLD + Duration::from_secs(1);
        let c = SshClient::new_with_mux(false);
        let mut held = Vec::new();
        for _ in 0..(MAX_CONNECTIONS_PER_HOST_NO_MUX - 1) {
            held.push(
                slot_within(&c, "h", long, ms)
                    .await
                    .unwrap()
                    .expect("a slot"),
            );
        }
        let err = slot_within(&c, "h", long, ms)
            .await
            .err()
            .expect("long waits");
        assert_eq!(err.code, codes::E_SSH, "{err:?}");
        let probe = slot_within(&c, "h", ms, ms).await.unwrap();
        assert!(probe.is_some(), "the probe's slot is kept");
        drop(probe);
        held.pop();
        assert!(slot_within(&c, "h", long, ms).await.unwrap().is_some());
    }

    /// The wait for a slot and the child share one wall clock: a call queued
    /// for most of it gets only the rest, not a fresh budget.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_mux_the_slot_wait_counts_against_the_wall_clock() {
        let c = SshClient::new_with_mux(false);
        let ms = Duration::from_millis(50);
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_HOST_NO_MUX {
            held.push(slot_within(&c, "h", ms, ms).await.unwrap().expect("a slot"));
        }
        // One slot frees after 150 ms of the 200 ms budget.
        let freed = held.pop();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            drop(freed);
        });
        let mut cmd = crate::proc::command("sh");
        cmd.args(["-c", "sleep 5"]);
        let started = std::time::Instant::now();
        let err = c
            .run_child("h", cmd, Duration::from_millis(200), None, "E_SSH")
            .await
            .expect_err("the wall clock ends it");
        let took = started.elapsed();
        release.await.unwrap();
        assert_eq!(err.code, codes::E_SSH_TIMEOUT, "{err:?}");
        assert!(took < Duration::from_millis(300), "{took:?}");
    }

    /// A WSL host runs `wsl.exe`, not an SSH handshake: never capped.
    #[test]
    fn without_mux_a_wsl_host_is_not_capped() {
        let _table = crate::wsl::TEST_TABLE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::wsl::set_for_tests(vec![("wsl-ubuntu".into(), "Ubuntu".into())]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let uncapped = rt.block_on(async {
            let c = SshClient::new_with_mux(false);
            let ms = Duration::from_millis(50);
            let mut all = true;
            for _ in 0..(MAX_CONNECTIONS_PER_HOST_NO_MUX * 3) {
                all &= slot_within(&c, "wsl-ubuntu", ms, ms)
                    .await
                    .unwrap()
                    .is_none();
            }
            all
        });
        crate::wsl::set_for_tests(Vec::new());
        assert!(uncapped);
    }

    #[test]
    fn toolchain_script_asks_the_users_shell_and_marks_every_line() {
        let s = toolchain_script(true);
        const PICK: &str =
            "s=\"${SHELL:-$(getent passwd \"$(id -un)\" 2>/dev/null | cut -d: -f7)}\"; ";
        assert!(s.starts_with(PICK), "{s}");
        assert!(s.contains("\"${s:-/bin/sh}\" -ilc "), "{s}");
        assert!(s.contains("FLEET-TC home=%s"), "{s}");
        assert!(s.contains("command -v tmux 2>/dev/null || true"), "{s}");
        assert!(s.contains("command -v claude 2>/dev/null || true"), "{s}");
        assert!(s.ends_with("</dev/null 2>/dev/null"), "{s}");
        let login = toolchain_script(false);
        assert!(login.starts_with(PICK), "{login}");
        assert!(login.contains("\"${s:-/bin/sh}\" -lc "), "{login}");
    }

    /// `wsl.exe --exec` leaves `$SHELL` unset: the script then asks the
    /// passwd database for the login shell instead of dropping to `/bin/sh`.
    #[cfg(unix)]
    #[test]
    fn toolchain_script_without_shell_uses_the_passwd_login_shell() {
        let has_getent = std::process::Command::new("sh")
            .args(["-c", "command -v getent"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_getent {
            return; // macOS: no getent; the /bin/sh fallback is the old behaviour
        }
        let pick = toolchain_script(false)
            .split_once("; ")
            .map(|(p, _)| p.to_string())
            .unwrap();
        let run = |shell: Option<&str>| {
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", &format!("{pick}; printf %s \"$s\"")]);
            cmd.env_remove("SHELL");
            if let Some(v) = shell {
                cmd.env("SHELL", v);
            }
            String::from_utf8(cmd.output().unwrap().stdout).unwrap()
        };
        assert_eq!(run(Some("/bin/zsh")), "/bin/zsh");
        let want = std::process::Command::new("sh")
            .args(["-c", "getent passwd \"$(id -un)\" | cut -d: -f7"])
            .output()
            .unwrap();
        let want = String::from_utf8(want.stdout).unwrap();
        assert_eq!(run(None), want.trim(), "the passwd login shell");
    }

    #[test]
    fn parse_toolchain_ignores_shell_noise_and_keeps_only_absolute_binaries() {
        let out = "Welcome to fishbowl\nFLEET-TC home=/Users/u\nFLEET-TC path=/opt/homebrew/bin:/usr/bin:/bin\nFLEET-TC tmux=/opt/homebrew/bin/tmux\nFLEET-TC claude=claude: aliased to /Users/u/.local/bin/claude\n";
        let tc = parse_toolchain(out).unwrap();
        assert_eq!(tc.home, "/Users/u");
        assert_eq!(tc.path, "/opt/homebrew/bin:/usr/bin:/bin");
        assert_eq!(tc.tmux.as_deref(), Some("/opt/homebrew/bin/tmux"));
        assert_eq!(tc.claude, None, "an alias text is not a path");
        assert!(
            parse_toolchain("FLEET-TC home=/u\n").is_none(),
            "no PATH, no toolchain"
        );
        assert!(parse_toolchain("").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn toolchain_is_resolved_once_and_a_failure_is_retried_after_the_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("calls");
        let bin = fake_ssh(dir.path(), &format!(
            "echo x >> '{c}'\n\
             n=$(wc -l < '{c}')\n\
             if [ \"$n\" -le 2 ]; then exit 255; fi\n\
             printf 'FLEET-TC home=/h\\nFLEET-TC path=/p/bin:/usr/bin\\nFLEET-TC tmux=/p/bin/tmux\\nFLEET-TC claude=\\n'",
            c = count.display()
        ));
        let c = SshClient::with_ssh_binary(bin);
        assert!(
            c.toolchain("h").await.is_none(),
            "interactive and login both failed"
        );
        assert_eq!(
            std::fs::read_to_string(&count).unwrap().lines().count(),
            2,
            "one interactive + one login attempt"
        );
        assert!(
            c.toolchain("h").await.is_none(),
            "negative cache: no new call"
        );
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 2);
        c.forget_toolchain_for_tests("h");
        let tc = c.toolchain("h").await.expect("resolved");
        assert_eq!(tc.path, "/p/bin:/usr/bin");
        assert_eq!(tc.tmux.as_deref(), Some("/p/bin/tmux"));
        let calls_after = std::fs::read_to_string(&count).unwrap().lines().count();
        assert!(c.toolchain("h").await.is_some());
        assert_eq!(
            std::fs::read_to_string(&count).unwrap().lines().count(),
            calls_after,
            "positive cache: no new call"
        );
    }

    /// `via_cli:local` / `via_host:local` on a desktop: the stdin-fed
    /// script runs here, the way `run_shell` treats `local`, and `ssh` is
    /// never spawned for a host that resolves to nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_with_stdin_on_local_spawns_locally_and_never_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("ssh-was-called");
        let bin = fake_ssh(
            dir.path(),
            &format!(
                "touch '{m}'; echo 'ssh: Could not resolve hostname local' >&2; exit 255",
                m = mark.display()
            ),
        );
        let c = SshClient::with_ssh_binary(bin);
        let script = crate::shell::quote("cat; printf '%s' done; printf '%s' err >&2");
        let args = ["bash", "-lc", script.as_str()];
        let out = c
            .run_with_stdin(
                "local",
                &args,
                b"hello ".to_vec(),
                Duration::from_secs(1),
                Duration::from_secs(10),
                1024,
            )
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello done");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err");
        assert!(!mark.exists(), "ssh must not be spawned for local");

        // The output cap and the wall clock hold on the local arm too.
        let out = c
            .run_with_stdin(
                "local",
                &args,
                b"0123456789".to_vec(),
                Duration::from_secs(1),
                Duration::from_secs(10),
                4,
            )
            .await
            .unwrap();
        assert_eq!(out.stdout, b"0123");
        let hang = crate::shell::quote("cat >/dev/null; sleep 30");
        let e = c
            .run_with_stdin(
                "local",
                &["bash", "-lc", hang.as_str()],
                Vec::new(),
                Duration::from_secs(1),
                Duration::from_millis(300),
                1024,
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_SSH_TIMEOUT, "{e:?}");
        assert!(!mark.exists());
    }
}
