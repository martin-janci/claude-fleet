//! `fleet-agent` — see the library (`src/lib.rs`) for what it is.
//!
//! This file only supplies the environment (who is running, where the binary
//! is, which config exists) and does the I/O; every decision is in the
//! library, where it is tested.

use clap::Parser;
use fleet_agent::cli::{self, Cli, Command, InstallEnv};
use fleet_agent::install::{self, Layout, RealSystemctl, SystemdStatus};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Run(args) => run(args),
        Command::Install(args) => match install_cmd(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => fail(&why),
        },
        Command::Status(args) => status(args.user),
        Command::Uninstall(args) => match uninstall_cmd(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => fail(&why),
        },
        Command::Update(args) => match update_cmd(args) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(why) => fail(&why),
        },
    }
}

/// `$HOME`, for the user scope's paths.
fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn update_cmd(args: cli::UpdateArgs) -> Result<bool, String> {
    let (layout, paths) = if args.user {
        let home = home().ok_or("--user needs $HOME")?;
        let config_home = config_home().ok_or("--user needs $XDG_CONFIG_HOME or $HOME")?;
        (
            Layout::user(&config_home),
            fleet_agent::update::UpdatePaths::user(&home),
        )
    } else {
        (Layout::system(), fleet_agent::update::UpdatePaths::system())
    };
    let config_path = args.config.clone().unwrap_or(layout.config_path.clone());
    let config = fleet_agent::config::load(&config_path)
        .map_err(|e| format!("{}: {e}", config_path.display()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("could not start the runtime: {e}"))?;
    runtime.block_on(fleet_agent::update::run(
        &config,
        &paths,
        &layout.unit_path,
        args.user,
        args.status,
        args.clear,
    ))
}

/// The agent's own state directory under `home`: the identity file the
/// desktop app on this machine reads, and the status line.
fn agent_state_dir(home: &std::path::Path) -> PathBuf {
    home.join(fleet_proto::identity::RELATIVE_PATH)
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state/fleet-agent"))
}

/// `uninstall`: the scope's unit (or LaunchAgent), config, update state and
/// the agent's own state files.
fn uninstall_cmd(args: cli::UninstallArgs) -> Result<(), String> {
    let mut out = std::io::stdout();
    if cfg!(target_os = "macos") {
        let home = home().ok_or("uninstall needs $HOME")?;
        let config_home = config_home().ok_or("uninstall needs $XDG_CONFIG_HOME or $HOME")?;
        let mut layout = fleet_agent::launchd::Layout::user(&home, &config_home);
        if let Some(c) = args.config {
            layout.config_path = c;
        }
        let paths = fleet_agent::update::UpdatePaths::user(&home);
        fleet_agent::launchd::uninstall(
            uid(),
            &layout,
            &[paths.state_dir.clone(), agent_state_dir(&home)],
            &mut fleet_agent::launchd::RealLaunchctl,
            &mut out,
        )?;
        binaries_note(&paths);
        return Ok(());
    }
    // Every update layout whose binaries stay, and every state directory
    // that goes.
    let mut kept = Vec::new();
    let mut state_dirs = Vec::new();
    let (scope, mut layout) = if args.user {
        let home = home().ok_or("--user needs $HOME")?;
        let config_home = config_home().ok_or("--user needs $XDG_CONFIG_HOME or $HOME")?;
        let paths = fleet_agent::update::UpdatePaths::user(&home);
        state_dirs.extend([paths.state_dir.clone(), agent_state_dir(&home)]);
        kept.push(paths);
        (install::Scope::User, Layout::user(&config_home))
    } else {
        if !is_root() {
            return Err(
                "the system unit needs root: run it with sudo, or pass --user \
                        for an agent installed with install --user"
                    .into(),
            );
        }
        let layout = Layout::system();
        let paths = fleet_agent::update::UpdatePaths::system();
        state_dirs.push(paths.state_dir.clone());
        kept.push(paths);
        // A system unit runs as `User=`: its identity and status files are
        // in THAT user's home, and with no update timer installed so are
        // the in-process updater's state and releases (review w01-6). Read
        // before the unit file goes.
        let run_home = std::fs::read_to_string(&layout.unit_path)
            .ok()
            .and_then(|u| install::unit_user(&u))
            .and_then(|u| install::lookup_home(&u).ok())
            .filter(|h| h.is_absolute());
        if let Some(home) = run_home {
            state_dirs.push(agent_state_dir(&home));
            let timer = layout
                .unit_path
                .with_file_name(fleet_agent::update::UPDATE_TIMER);
            if !timer.exists() {
                let paths = fleet_agent::update::UpdatePaths::user(&home);
                state_dirs.push(paths.state_dir.clone());
                kept.push(paths);
            }
        }
        (
            install::Scope::System {
                run_as: String::new(),
            },
            layout,
        )
    };
    if let Some(c) = args.config {
        layout.config_path = c;
    }
    install::uninstall(&scope, &layout, &state_dirs, &mut RealSystemctl, &mut out)?;
    for paths in &kept {
        binaries_note(paths);
    }
    Ok(())
}

/// What `uninstall` leaves: the binaries, which may be in use elsewhere.
fn binaries_note(paths: &fleet_agent::update::UpdatePaths) {
    println!(
        "kept the binaries: {} and {} (remove them by hand when nothing else runs them)",
        paths.root.display(),
        paths.default_link.display()
    );
}

fn fail(why: &str) -> ExitCode {
    eprintln!("fleet-agent: {why}");
    ExitCode::FAILURE
}

/// `$XDG_CONFIG_HOME`, else `~/.config`.
fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

fn run(args: cli::RunArgs) -> ExitCode {
    // The journal adds its own timestamps; tracing adds levels and targets.
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let fmt = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    // The config is read after the subscriber is up (it logs its own
    // refusals), so the layer is installed unconditionally and
    // `report_errors` gates the FLUSH instead (`conn::serve`); a disabled
    // agent's ring wraps at RING_CAP and costs nothing.
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt)
        .with(fleet_agent::report::ReportLayer)
        .init();
    // launchd appends stderr to one file for ever (review w46-3): cap it
    // here, now and hourly. A no-op wherever stderr is not that file.
    #[cfg(unix)]
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        fleet_agent::log_cap::watch_stderr(fleet_agent::launchd::log_path(&home));
    }
    // Settled before the runtime's threads exist: it may set
    // `RUNTIME_DIRECTORY`, which the hub's `update_now` line reads to know
    // where to drop `update-now`. And before the config is read: a new
    // build that cannot start (one that refuses the config) is rolled back
    // here, never reaching its pass (review w09-2).
    let self_update = self_update_plan();
    if let Some(plan) = &self_update {
        plan.guard_start();
    }
    // With no flags: the user's own config if there is one, else the system's.
    let default_config = config_home()
        .map(|h| Layout::user(&h).config_path)
        .filter(|p| p.exists())
        .or_else(|| Some(Layout::system().config_path).filter(|p| p.exists()));
    let config = match cli::run_config(&args, default_config, &mut std::io::stdin()) {
        Ok(c) => c,
        Err(why) => return fail(&why),
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return fail(&format!("could not start the runtime: {e}")),
    };
    match runtime.block_on(fleet_agent::conn::run(config, self_update)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => fail(&why),
    }
}

/// The in-process updater, where no `fleet-agent-update.timer` runs one.
fn self_update_plan() -> Option<fleet_agent::self_update::SelfUpdate> {
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let plan = fleet_agent::self_update::plan(
        &argv,
        home().as_deref(),
        config_home().as_deref(),
        is_root(),
        std::env::var(fleet_agent::self_update::ENV_SWITCH)
            .ok()
            .as_deref(),
        |p| p.exists(),
        std::env::var_os("PATH"),
        std::env::current_dir().ok(),
    )?;
    // Under systemd `RuntimeDirectory=` names where the poke lands already;
    // elsewhere it lands in the updater's own directory. `run` watches
    // whichever it is.
    if !fleet_agent::self_update::may_replace(&plan.link, dir_writable) {
        tracing::warn!(
            link = %plan.link.display(),
            "[agent] self-update is off: this user cannot replace the binary (it is root's). \
             Install with --auto-update (a root timer) or as --user to keep it updated"
        );
        return None;
    }
    let mut plan = plan;
    // Before anything can re-point `current` (review w03-1).
    plan.started_as = fleet_agent::self_update::started_as();
    match std::env::var_os("RUNTIME_DIRECTORY").filter(|d| !d.is_empty()) {
        Some(d) => plan.poke_dir = PathBuf::from(d),
        None => {
            if std::fs::create_dir_all(&plan.poke_dir).is_ok() {
                std::env::set_var("RUNTIME_DIRECTORY", &plan.poke_dir);
            }
        }
    }
    Some(plan)
}

fn install_cmd(args: cli::InstallArgs) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        return install_launchd(args);
    }
    let binary = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("where is this binary? {e}"))?;
    // Started through the update layout's symlink, `current_exe` names one
    // release's directory; the unit must keep running the symlink.
    let (layout, paths) = match (args.user, home(), config_home()) {
        (true, Some(h), Some(c)) => (Layout::user(&c), fleet_agent::update::UpdatePaths::user(&h)),
        _ => (Layout::system(), fleet_agent::update::UpdatePaths::system()),
    };
    let existing = std::fs::read_to_string(&layout.unit_path)
        .ok()
        .and_then(|u| fleet_agent::update::unit_binary(&u));
    let binary =
        fleet_agent::update::stable_binary(&binary, &paths.root, existing, &paths.default_link);
    let env = InstallEnv {
        binary,
        root: is_root(),
        sudo_user: std::env::var("SUDO_USER").ok().filter(|u| !u.is_empty()),
        config_home: config_home(),
        systemd: systemd_status(),
    };
    let plan = cli::install_plan(&args, &env, install::lookup_user, &mut std::io::stdin())?;
    install::install(&plan, &mut RealSystemctl, &mut std::io::stdout())
}

/// `install` on macOS: a LaunchAgent (`fleet_agent::launchd`).
fn install_launchd(args: cli::InstallArgs) -> Result<(), String> {
    let binary = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("where is this binary? {e}"))?;
    let binary = match home() {
        Some(h) => {
            let paths = fleet_agent::update::UpdatePaths::user(&h);
            fleet_agent::update::stable_binary(&binary, &paths.root, None, &paths.default_link)
        }
        None => binary,
    };
    let env = cli::LaunchdEnv {
        binary,
        root: is_root(),
        uid: uid(),
        home: home(),
        config_home: config_home(),
    };
    let plan = cli::launchd_plan(&args, &env, &mut std::io::stdin())?;
    fleet_agent::launchd::install(
        &plan,
        &mut fleet_agent::launchd::RealLaunchctl,
        &mut std::io::stdout(),
    )
}

/// `status` on macOS: launchd's view of the job, and the agent's own last
/// status line from its status file.
fn status_launchd() -> ExitCode {
    use fleet_agent::launchd;
    let out = match std::process::Command::new("launchctl")
        .args(launchd::print_args(uid()))
        .output()
    {
        Ok(out) => out,
        Err(e) => return fail(&format!("could not run launchctl: {e}")),
    };
    let state = launchd::parse_print(&String::from_utf8_lossy(&out.stdout));
    println!(
        "{} (launchd, gui/{}): {}",
        launchd::LABEL,
        uid(),
        state.as_deref().unwrap_or("not loaded")
    );
    let line = home()
        .and_then(|h| std::fs::read_to_string(h.join(fleet_agent::conn::STATUS_FILE)).ok())
        .map(|l| l.trim().to_string())
        .unwrap_or_default();
    if !line.is_empty() {
        println!("agent: {line}");
    }
    if let Some(id) = home().and_then(|h| fleet_proto::identity::read(&h)) {
        println!("this machine is {} on its hub", id.host_alias);
    }
    if state.as_deref() == Some("running") && line.starts_with(fleet_agent::conn::CONNECTED) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    }
}

#[cfg(unix)]
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn uid() -> u32 {
    0
}

/// Running as root.
#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// `libc` is a unix-only dependency (see Cargo.toml): this crate is not
/// built for anything else yet, but an unconditional `libc::geteuid()` would
/// still fail to compile there, so the one call site is guarded.
#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

/// `access(dir, W_OK)` for this process's real ids (review w13-2).
#[cfg(unix)]
fn dir_writable(dir: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn dir_writable(_: &std::path::Path) -> bool {
    true
}

/// The real probe behind [`install::SystemdStatus`]: is systemd this host's
/// running init, and does `systemctl` resolve on `$PATH`? Both are read
/// here, in `main`'s I/O, and handed to the library as data so
/// `cli::install_plan`'s refusal stays a pure function of its inputs.
fn systemd_status() -> SystemdStatus {
    SystemdStatus {
        init_running: Path::new("/run/systemd/system").exists(),
        systemctl_on_path: std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join("systemctl").is_file()))
            .unwrap_or(false),
    }
}

fn status(user: bool) -> ExitCode {
    if cfg!(target_os = "macos") {
        return status_launchd();
    }
    let out = match std::process::Command::new("systemctl")
        .args(install::show_args(user))
        .output()
    {
        Ok(out) => out,
        Err(e) => return fail(&format!("could not run systemctl: {e}")),
    };
    // systemctl that failed outright (no user bus over ssh/sudo) says why
    // on stderr (w76-7).
    if !out.status.success() && out.stdout.iter().all(u8::is_ascii_whitespace) {
        let why = String::from_utf8_lossy(&out.stderr);
        println!(
            "{} ({}): systemctl failed: {}",
            install::UNIT_NAME,
            if user { "user" } else { "system" },
            why.trim()
        );
        return ExitCode::from(3);
    }
    let state = install::parse_show(&String::from_utf8_lossy(&out.stdout));
    if let Some(hint) = state.not_installed(user) {
        println!("{hint}");
        return ExitCode::from(3);
    }
    let scope = if user { "user" } else { "system" };
    println!(
        "{} ({scope}): {} ({})",
        install::UNIT_NAME,
        if state.active.is_empty() {
            "unknown"
        } else {
            &state.active
        },
        state.sub
    );
    if !state.status_text.is_empty() {
        println!("agent: {}", state.status_text);
    }
    if state.connected() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    }
}
