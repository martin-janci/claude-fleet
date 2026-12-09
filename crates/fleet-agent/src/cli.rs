//! The command line: `run`, `install`, `status`, `update`, `uninstall`.
//!
//! Parsing and the decisions that follow from the flags are here and are pure;
//! `main.rs` supplies the environment (who is running, where the binary is)
//! and does the I/O.

use crate::config::{self, Config};
use crate::conn::Endpoint;
use crate::install::{Layout, Plan, Scope, SystemdStatus};
use crate::launchd;
use clap::{Args, Parser, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(
    name = "fleet-agent",
    version,
    about = "Dial a claude-fleet hub and run what it asks, for a host the hub cannot reach"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Dial the hub and serve it, reconnecting for as long as this runs.
    Run(RunArgs),
    /// Write a systemd unit that runs the agent, then enable and start it —
    /// on macOS, a LaunchAgent for the user running it. On Linux it needs
    /// systemd already running; refuses cleanly, before writing anything,
    /// otherwise — see `run` for how to run the agent under your own
    /// supervisor instead.
    Install(InstallArgs),
    /// Is the service running, and is it connected to its hub?
    Status(StatusArgs),
    /// One update pass: ask the hub what this host should run, and install
    /// it when the hub says to (a pin, a required update, a rollback, or
    /// `update.agent.mode = automatic`) — checked against the signed
    /// release, restarted, and rolled back when it does not reconnect.
    /// `install --auto-update` runs it from a timer.
    Update(UpdateArgs),
    /// Stop the service and remove what `install` wrote: the unit (and the
    /// update timer), or the LaunchAgent on macOS, the config holding this
    /// host's token, and the updater's state. The sessions the agent
    /// started keep running; the binaries stay.
    Uninstall(UninstallArgs),
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// The user unit instead of the system one (which needs root).
    #[arg(long)]
    pub user: bool,
    /// The config to remove, when `install --config` put it elsewhere.
    #[arg(long)]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// The user unit's agent instead of the system one.
    #[arg(long)]
    pub user: bool,
    /// The agent's config (its hub and token) instead of the scope's.
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Print the updater's state and exit.
    #[arg(long, conflicts_with = "clear")]
    pub status: bool,
    /// After an operator sorted out a rollback failure: forget it.
    #[arg(long)]
    pub clear: bool,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// The config `install` wrote. The way the service runs: the token stays
    /// out of the process list.
    #[arg(long, conflicts_with_all = ["hub", "token", "token_file"])]
    pub config: Option<PathBuf>,
    /// The hub's URL, e.g. https://hub.example.
    #[arg(long, requires = "token_source")]
    pub hub: Option<String>,
    /// This host's per-host bearer token. Visible in the process list and
    /// your shell history: prefer --token-file.
    #[arg(long, requires = "hub", group = "token_source")]
    pub token: Option<String>,
    /// A file holding the token, or `-` to read it from stdin.
    #[arg(long, requires = "hub", group = "token_source")]
    pub token_file: Option<PathBuf>,
    /// Allow a plain http:// or ws:// hub. For a loopback test only: the
    /// token crosses the network in clear.
    #[arg(long)]
    pub insecure: bool,
    /// A PEM bundle to trust instead of the system roots.
    #[arg(long)]
    pub ca_file: Option<PathBuf>,
    /// The loopback port the hook relay listens on (127.0.0.1); `0` turns
    /// it off. With --hub only: a --config run reads it from the config.
    #[arg(long, requires = "hub")]
    pub hook_port: Option<u16>,
    /// An http:// proxy to reach the hub through (CONNECT); without it,
    /// HTTPS_PROXY / ALL_PROXY apply unless NO_PROXY names the hub; `""`
    /// for none. With --hub only: a --config run reads it from the config.
    #[arg(long, requires = "hub")]
    pub proxy: Option<String>,
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("token_source").required(true))]
pub struct InstallArgs {
    /// The hub's URL, e.g. https://hub.example.
    #[arg(long)]
    pub hub: String,
    /// This host's per-host bearer token (written to the 0600 config, never
    /// to the unit). Visible in the process list and your shell history:
    /// prefer --token-file.
    #[arg(long, group = "token_source")]
    pub token: Option<String>,
    /// A file holding the token, or `-` to read it from stdin — e.g.
    /// `fleet-hub agent-token <host>` on the hub, pasted here.
    #[arg(long, group = "token_source")]
    pub token_file: Option<PathBuf>,
    /// A user unit instead of a system one: no root needed, but it stops at
    /// logout unless lingering is enabled (`loginctl enable-linger`).
    #[arg(long)]
    pub user: bool,
    /// Who the system unit runs as. Defaults to the user who ran sudo.
    #[arg(long, conflicts_with = "user")]
    pub run_as: Option<String>,
    /// Allow a plain http:// or ws:// hub (loopback tests only).
    #[arg(long)]
    pub insecure: bool,
    /// A PEM bundle to trust instead of the system roots; `""` for the
    /// system roots, dropping the bundle a previous install configured.
    #[arg(long, value_parser = ca_file_parser())]
    pub ca_file: Option<PathBuf>,
    /// Where to write the config, instead of the scope's standard place.
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Write the files but leave systemd alone.
    #[arg(long)]
    pub no_start: bool,
    /// Also install `fleet-agent-update.timer`: every six hours, install
    /// what the hub decides for this host (`fleet-agent update`).
    #[arg(long)]
    pub auto_update: bool,
    /// The loopback port (127.0.0.1) on which the agent relays this host's
    /// Claude Code hooks to the hub; `0` turns the relay off and leaves the
    /// hooks on the hub's public URL.
    #[arg(long)]
    pub hook_port: Option<u16>,
    /// An http:// proxy to reach the hub through (CONNECT), written to the
    /// config — a service does not see your shell's HTTPS_PROXY. `""` for
    /// none, whatever the environment says.
    #[arg(long)]
    pub proxy: Option<String>,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Ask about the user unit instead of the system one.
    #[arg(long)]
    pub user: bool,
}

/// What `install` needs from the environment it runs in.
#[derive(Debug, Clone)]
pub struct InstallEnv {
    /// This binary, absolute.
    pub binary: PathBuf,
    /// Running as root.
    pub root: bool,
    /// `$SUDO_USER`, the person behind `sudo`.
    pub sudo_user: Option<String>,
    /// `$XDG_CONFIG_HOME`, else `~/.config`.
    pub config_home: Option<PathBuf>,
    /// Whether this host can run a systemd unit — checked first, before any
    /// other input, so a host with no systemd is refused before anything
    /// else about the plan is even considered.
    pub systemd: SystemdStatus,
}

/// The token from `--token`, or read from `--token-file` (`-` for `stdin`),
/// with the line ending a file or a paste leaves on it removed.
pub fn read_token(
    token: Option<&str>,
    file: Option<&std::path::Path>,
    stdin: &mut dyn std::io::Read,
) -> Result<String, String> {
    let raw = match (token, file) {
        (Some(t), _) => t.to_string(),
        (None, Some(path)) if path.as_os_str() == "-" => {
            let mut text = String::new();
            stdin
                .read_to_string(&mut text)
                .map_err(|e| format!("reading the token from stdin: {e}"))?;
            text
        }
        (None, Some(path)) => std::fs::read_to_string(path)
            .map_err(|e| format!("reading the token from {}: {e}", path.display()))?,
        (None, None) => return Err("no token: pass --token-file (or --token)".into()),
    };
    let token = raw.trim_end_matches(['\n', '\r']).to_string();
    if token.is_empty() {
        return Err("the token is empty".into());
    }
    Ok(token)
}

/// The config `run` will use: from `--config`, from `--hub`/`--token`, or
/// from `default_config` when neither is given.
pub fn run_config(
    args: &RunArgs,
    default_config: Option<PathBuf>,
    stdin: &mut dyn std::io::Read,
) -> Result<Config, String> {
    let config = match (&args.hub, &args.config) {
        (Some(hub), _) => {
            let config = Config {
                hub: hub.clone(),
                token: read_token(args.token.as_deref(), args.token_file.as_deref(), stdin)?,
                insecure: args.insecure,
                ca_file: args.ca_file.clone(),
                report_errors: config::default_report_errors(),
                hook_port: args.hook_port.unwrap_or_else(config::default_hook_port),
                proxy: args.proxy.clone(),
            };
            config::check_token(&config.token).map_err(|e| e.to_string())?;
            config
        }
        (_, Some(path)) => config::load(path).map_err(|e| e.to_string())?,
        _ => {
            let path = default_config.ok_or(
                "no config: pass --config, or --hub and --token, or run `fleet-agent install`",
            )?;
            config::load(&path).map_err(|e| e.to_string())?
        }
    };
    // Checked here as well as at dial time, so a plain hub is refused at
    // startup rather than as a reconnect loop.
    Endpoint::parse(&config.hub, config.insecure)?;
    check_proxy(config.proxy.as_deref())?;
    Ok(config)
}

/// A configured proxy that will not parse is refused up front, not as a
/// reconnect loop.
fn check_proxy(proxy: Option<&str>) -> Result<(), String> {
    match proxy {
        Some(p) if !p.trim().is_empty() => crate::proxy::Proxy::parse(p).map(|_| ()),
        _ => Ok(()),
    }
}

/// `--ca-file` as given, `""` included (clap's own `PathBuf` parser refuses
/// an empty value, and `""` is how a reinstall drops the bundle, w97-1).
fn ca_file_parser() -> impl clap::builder::TypedValueParser<Value = PathBuf> {
    use clap::builder::TypedValueParser as _;
    clap::builder::OsStringValueParser::new().map(PathBuf::from)
}

/// The config `install` writes, from its flags — the same on both
/// supervisors. Refuses before anything is written.
fn install_config(args: &InstallArgs, stdin: &mut dyn std::io::Read) -> Result<Config, String> {
    Endpoint::parse(&args.hub, args.insecure)?;
    // The service runs in the user's home, not the directory `install` ran
    // in, so a relative bundle would resolve somewhere else and fail every
    // start: a service that restarts forever.
    if let Some(ca) = args
        .ca_file
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty() && !p.is_absolute())
    {
        return Err(format!(
            "--ca-file {} is relative; pass an absolute path (the service does \
             not run in this directory)",
            ca.display()
        ));
    }
    check_proxy(args.proxy.as_deref())?;
    let token = read_token(args.token.as_deref(), args.token_file.as_deref(), stdin)?;
    config::check_token(&token).map_err(|e| e.to_string())?;
    Ok(Config {
        hub: args.hub.clone(),
        token,
        insecure: args.insecure,
        // `--ca-file ""` means the system roots.
        ca_file: args.ca_file.clone().filter(|p| !p.as_os_str().is_empty()),
        report_errors: config::default_report_errors(),
        hook_port: args.hook_port.unwrap_or_else(config::default_hook_port),
        proxy: args.proxy.clone(),
    })
}

/// A re-install keeps what the config at `path` held beyond the flags
/// (w76-2): `report_errors`, and the proxy, CA bundle and hook port when
/// their flag was not given (`--proxy ""` still clears the proxy). The CA
/// bundle is kept only for the same hub (w97-1): it replaces the system
/// roots, so an old private CA would refuse a re-pointed hub on every start;
/// `--ca-file ""` drops it. A config that is missing or unreadable keeps
/// nothing.
fn keep_existing(config: &mut Config, args: &InstallArgs, path: &Path) {
    let Ok(old) = config::load(path) else {
        return;
    };
    config.report_errors = old.report_errors;
    if args.proxy.is_none() {
        config.proxy = old.proxy;
    }
    if args.ca_file.is_none() && old.hub == args.hub {
        config.ca_file = old.ca_file;
    }
    if args.hook_port.is_none() {
        config.hook_port = old.hook_port;
    }
}

/// What `install` needs on macOS.
#[derive(Debug, Clone)]
pub struct LaunchdEnv {
    pub binary: PathBuf,
    pub root: bool,
    pub uid: u32,
    /// `$HOME`.
    pub home: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME`, else `~/.config`.
    pub config_home: Option<PathBuf>,
}

/// `install` on macOS: a LaunchAgent for the user running it
/// ([`crate::launchd`]). `--user` is implied; there is no system scope.
pub fn launchd_plan(
    args: &InstallArgs,
    env: &LaunchdEnv,
    stdin: &mut dyn std::io::Read,
) -> Result<launchd::Plan, String> {
    if env.root || args.run_as.is_some() {
        return Err(
            "on macOS the agent is a LaunchAgent of the user whose sessions it runs: \
             run `fleet-agent install --user` as that user, without sudo"
                .into(),
        );
    }
    let mut config = install_config(args, stdin)?;
    let home = env.home.clone().ok_or("install needs $HOME")?;
    let config_home = env
        .config_home
        .clone()
        .ok_or("install needs $XDG_CONFIG_HOME or $HOME to find ~/.config")?;
    let mut layout = launchd::Layout::user(&home, &config_home);
    if let Some(path) = &args.config {
        if !path.is_absolute() {
            return Err(format!(
                "--config {} is relative; pass an absolute path",
                path.display()
            ));
        }
        layout.config_path = path.clone();
    }
    keep_existing(&mut config, args, &layout.config_path);
    Ok(launchd::Plan {
        binary: env.binary.clone(),
        home,
        layout,
        config,
        uid: env.uid,
        start: !args.no_start,
        auto_update: args.auto_update,
    })
}

/// Turn `install`'s flags into a [`Plan`], refusing anything wrong BEFORE a
/// file is written. `owner_of` resolves the system scope's user to a uid/gid.
///
/// The systemd check comes first, ahead of every other check: a host with no
/// systemd to install a unit on is refused before a bad hub URL or an empty
/// token even gets a chance to complain about itself, and — the point that
/// matters — before anything is written.
pub fn install_plan(
    args: &InstallArgs,
    env: &InstallEnv,
    owner_of: impl Fn(&str) -> Result<(u32, u32), String>,
    stdin: &mut dyn std::io::Read,
) -> Result<Plan, String> {
    if !env.systemd.available() {
        return Err(env.systemd.refusal());
    }
    let mut config = install_config(args, stdin)?;
    let (scope, mut layout, owner) = if args.user {
        let home = env
            .config_home
            .clone()
            .ok_or("--user needs $XDG_CONFIG_HOME or $HOME to find ~/.config")?;
        (Scope::User, Layout::user(&home), None)
    } else {
        if !env.root {
            return Err(
                "a system unit needs root: run this with sudo, or pass --user \
                        for a unit of your own"
                    .into(),
            );
        }
        // The agent drives ONE user's tmux and Claude. Root's are never the
        // sessions the operator meant, so root is not guessed.
        let run_as = args
            .run_as
            .clone()
            .or_else(|| env.sudo_user.clone())
            .filter(|u| u != "root")
            .ok_or(
                "whose sessions should the agent run? pass --run-as <user> \
                 (it defaults to the user who ran sudo, and never to root)",
            )?;
        let owner = owner_of(&run_as)?;
        (Scope::System { run_as }, Layout::system(), Some(owner))
    };
    if let Some(path) = &args.config {
        layout.config_path = path.clone();
    }
    keep_existing(&mut config, args, &layout.config_path);
    Ok(Plan {
        scope,
        binary: env.binary.clone(),
        layout,
        config,
        owner,
        start: !args.no_start,
        auto_update: args.auto_update,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("fleet-agent").chain(args.iter().copied()))
    }

    fn install_args(args: &[&str]) -> InstallArgs {
        match parse(args).unwrap().command {
            Command::Install(a) => a,
            other => panic!("{other:?}"),
        }
    }

    fn env(root: bool, sudo_user: Option<&str>) -> InstallEnv {
        InstallEnv {
            binary: PathBuf::from("/usr/local/bin/fleet-agent"),
            root,
            sudo_user: sudo_user.map(str::to_string),
            config_home: Some(PathBuf::from("/home/alice/.config")),
            systemd: SystemdStatus {
                init_running: true,
                systemctl_on_path: true,
            },
        }
    }

    fn uid_1000(_: &str) -> Result<(u32, u32), String> {
        Ok((1000, 1000))
    }

    #[test]
    fn uninstall_parses_its_scope() {
        match parse(&["uninstall", "--user"]).unwrap().command {
            Command::Uninstall(a) => assert!(a.user && a.config.is_none()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    fn mac(root: bool) -> LaunchdEnv {
        LaunchdEnv {
            binary: PathBuf::from("/Users/alice/.local/bin/fleet-agent"),
            root,
            uid: 501,
            home: Some(PathBuf::from("/Users/alice")),
            config_home: Some(PathBuf::from("/Users/alice/.config")),
        }
    }

    #[test]
    fn a_mac_install_is_a_launch_agent_of_the_user_running_it() {
        let a = install_args(&[
            "install",
            "--user",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--proxy",
            "http://proxy.corp:3128",
        ]);
        let plan = launchd_plan(&a, &mac(false), &mut std::io::empty()).unwrap();
        assert_eq!(plan.uid, 501);
        assert_eq!(
            plan.layout.plist_path,
            PathBuf::from("/Users/alice/Library/LaunchAgents/sk.rlt.fleet-agent.plist")
        );
        assert_eq!(
            plan.layout.config_path,
            PathBuf::from("/Users/alice/.config/fleet-agent/config.json")
        );
        assert_eq!(plan.config.proxy.as_deref(), Some("http://proxy.corp:3128"));
        assert!(plan.start);

        // No --user needed: there is no other scope on a Mac.
        let a = install_args(&["install", "--hub", "https://hub.example", "--token", "t"]);
        assert!(launchd_plan(&a, &mac(false), &mut std::io::empty()).is_ok());
    }

    #[test]
    fn a_mac_install_refuses_sudo_a_run_as_and_a_bad_proxy() {
        let a = install_args(&["install", "--hub", "https://hub.example", "--token", "t"]);
        let err = launchd_plan(&a, &mac(true), &mut std::io::empty()).unwrap_err();
        assert!(err.contains("without sudo"), "{err}");

        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--run-as",
            "bob",
        ]);
        assert!(launchd_plan(&a, &mac(false), &mut std::io::empty()).is_err());

        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--proxy",
            "socks5://proxy:1080",
        ]);
        let err = launchd_plan(&a, &mac(false), &mut std::io::empty()).unwrap_err();
        assert!(err.contains("http://"), "{err}");
    }

    #[test]
    fn install_refuses_a_plain_hub_without_insecure() {
        let a = install_args(&["install", "--hub", "ws://hub.example", "--token", "t"]);
        let err = install_plan(
            &a,
            &env(true, Some("alice")),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap_err();
        assert!(err.contains("--insecure"), "{err}");

        let a = install_args(&[
            "install",
            "--hub",
            "http://127.0.0.1:1",
            "--token",
            "t",
            "--insecure",
        ]);
        let plan = install_plan(
            &a,
            &env(true, Some("alice")),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap();
        assert!(
            plan.config.insecure,
            "the flag reaches the config `run` reads"
        );
    }

    #[test]
    fn a_system_install_runs_as_the_sudo_user_and_gives_them_the_config() {
        let a = install_args(&["install", "--hub", "https://hub.example", "--token", "t"]);
        let plan = install_plan(
            &a,
            &env(true, Some("alice")),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap();
        assert_eq!(
            plan.scope,
            Scope::System {
                run_as: "alice".into()
            }
        );
        assert_eq!(plan.layout, Layout::system());
        assert_eq!(plan.owner, Some((1000, 1000)));
        assert_eq!(plan.binary, PathBuf::from("/usr/local/bin/fleet-agent"));
        assert_eq!(plan.config.token, "t");
        assert!(plan.start);
    }

    /// w76-2: installing again keeps what the config held beyond the flags.
    #[test]
    fn a_reinstall_keeps_report_errors_and_the_proxy_from_the_existing_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = path.to_str().unwrap();
        let first = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--config",
            cfg,
            "--proxy",
            "http://proxy.corp:3128",
        ]);
        let mut plan = install_plan(
            &first,
            &env(true, Some("alice")),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap();
        plan.config.report_errors = false;
        config::write(&path, &plan.config, None).unwrap();
        let again = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--config",
            cfg,
        ]);
        let plan = install_plan(
            &again,
            &env(true, Some("alice")),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap();
        assert!(!plan.config.report_errors);
        assert_eq!(plan.config.proxy.as_deref(), Some("http://proxy.corp:3128"));
        let cleared = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--config",
            cfg,
            "--proxy",
            "",
        ]);
        let plan = install_plan(
            &cleared,
            &env(true, Some("alice")),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap();
        assert_eq!(plan.config.proxy.as_deref(), Some(""));
    }

    /// w97-1: the CA bundle is kept for the same hub only, and `--ca-file
    /// ""` drops it.
    #[test]
    fn a_reinstall_keeps_the_ca_file_only_for_the_same_hub() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = path.to_str().unwrap();
        let plan_for = |extra: &[&str]| {
            let mut argv = vec!["install", "--token", "t", "--config", cfg];
            argv.extend_from_slice(extra);
            install_plan(
                &install_args(&argv),
                &env(true, Some("alice")),
                uid_1000,
                &mut std::io::empty(),
            )
            .unwrap()
        };
        let first = plan_for(&[
            "--hub",
            "https://hub.example",
            "--ca-file",
            "/etc/fleet/ca.pem",
        ]);
        config::write(&path, &first.config, None).unwrap();
        let ca = Some(PathBuf::from("/etc/fleet/ca.pem"));
        assert_eq!(
            plan_for(&["--hub", "https://hub.example"]).config.ca_file,
            ca
        );
        assert_eq!(
            plan_for(&["--hub", "https://other.example"]).config.ca_file,
            None
        );
        assert_eq!(
            plan_for(&["--hub", "https://hub.example", "--ca-file", ""])
                .config
                .ca_file,
            None
        );
    }

    /// The guard fires before anything else: no Plan is built, so nothing
    /// `install` could write ever gets a chance to.
    #[test]
    fn install_refuses_before_anything_else_when_there_is_no_systemd() {
        let a = install_args(&["install", "--hub", "https://hub.example", "--token", "t"]);
        let mut e = env(true, Some("alice"));
        e.systemd = SystemdStatus {
            init_running: false,
            systemctl_on_path: true,
        };
        let err = install_plan(&a, &e, uid_1000, &mut std::io::empty()).unwrap_err();
        assert!(err.contains("/run/systemd/system does not exist"), "{err}");
        assert!(err.contains("nothing was written"), "{err}");
        assert!(err.contains("fleet-agent run"), "{err}");

        let mut e = env(true, Some("alice"));
        e.systemd = SystemdStatus {
            init_running: true,
            systemctl_on_path: false,
        };
        let err = install_plan(&a, &e, uid_1000, &mut std::io::empty()).unwrap_err();
        assert!(err.contains("systemctl is not"), "{err}");
    }

    /// The literal requirement: after a no-systemd refusal, the path
    /// `install` would have written the config to does not exist.
    #[test]
    fn no_systemd_means_the_config_path_never_exists() {
        let dir = tempfile::tempdir().unwrap();
        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--user",
        ]);
        let mut e = env(false, None);
        e.config_home = Some(dir.path().to_path_buf());
        e.systemd = SystemdStatus {
            init_running: false,
            systemctl_on_path: false,
        };
        let expected_config = Layout::user(dir.path()).config_path;
        assert!(install_plan(&a, &e, uid_1000, &mut std::io::empty()).is_err());
        assert!(!expected_config.exists());
    }

    #[test]
    fn a_system_install_needs_root() {
        let a = install_args(&["install", "--hub", "https://hub.example", "--token", "t"]);
        let err = install_plan(&a, &env(false, None), uid_1000, &mut std::io::empty()).unwrap_err();
        assert!(err.contains("--user"), "it names the alternative: {err}");
    }

    /// Root with nobody behind sudo: the agent would drive root's tmux, which
    /// is never the sessions the operator meant.
    #[test]
    fn a_system_install_will_not_guess_root() {
        let a = install_args(&["install", "--hub", "https://hub.example", "--token", "t"]);
        let err = install_plan(&a, &env(true, None), uid_1000, &mut std::io::empty()).unwrap_err();
        assert!(err.contains("--run-as"), "{err}");
        let err = install_plan(
            &a,
            &env(true, Some("root")),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap_err();
        assert!(err.contains("--run-as"), "{err}");

        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--run-as",
            "bob",
        ]);
        let plan = install_plan(&a, &env(true, None), uid_1000, &mut std::io::empty()).unwrap();
        assert_eq!(
            plan.scope,
            Scope::System {
                run_as: "bob".into()
            }
        );
    }

    #[test]
    fn a_user_install_writes_under_the_config_home_and_keeps_its_own_owner() {
        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--user",
        ]);
        let plan = install_plan(&a, &env(false, None), uid_1000, &mut std::io::empty()).unwrap();
        assert_eq!(plan.scope, Scope::User);
        assert_eq!(
            plan.layout,
            Layout::user(std::path::Path::new("/home/alice/.config"))
        );
        assert_eq!(plan.owner, None);
    }

    #[test]
    fn install_flags_override_the_config_path_and_starting() {
        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "t",
            "--user",
            "--config",
            "/srv/agent.json",
            "--no-start",
        ]);
        let plan = install_plan(&a, &env(false, None), uid_1000, &mut std::io::empty()).unwrap();
        assert_eq!(plan.layout.config_path, PathBuf::from("/srv/agent.json"));
        assert!(!plan.start);
    }

    #[test]
    fn install_refuses_a_relative_ca_file() {
        let with_ca = |ca: &str| {
            install_args(&[
                "install",
                "--hub",
                "https://hub.example",
                "--token",
                "t",
                "--user",
                "--ca-file",
                ca,
            ])
        };
        let err = install_plan(
            &with_ca("ca.pem"),
            &env(false, None),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap_err();
        assert!(err.contains("--ca-file"), "{err}");
        let plan = install_plan(
            &with_ca("/etc/fleet/ca.pem"),
            &env(false, None),
            uid_1000,
            &mut std::io::empty(),
        )
        .unwrap();
        assert_eq!(
            plan.config.ca_file,
            Some(PathBuf::from("/etc/fleet/ca.pem"))
        );
    }

    #[test]
    fn install_refuses_a_token_that_cannot_be_a_header() {
        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token",
            "a b",
            "--user",
        ]);
        assert!(install_plan(&a, &env(false, None), uid_1000, &mut std::io::empty()).is_err());
    }

    #[test]
    fn run_takes_its_hub_from_the_flags_or_the_config() {
        let run = |args: &[&str]| match parse(args).unwrap().command {
            Command::Run(a) => a,
            other => panic!("{other:?}"),
        };
        let c = run_config(
            &run(&["run", "--hub", "https://h.example", "--token", "t"]),
            None,
            &mut std::io::empty(),
        )
        .unwrap();
        assert_eq!(
            (c.hub.as_str(), c.token.as_str(), c.insecure),
            ("https://h.example", "t", false)
        );

        let err = run_config(
            &run(&["run", "--hub", "ws://h.example", "--token", "t"]),
            None,
            &mut std::io::empty(),
        )
        .unwrap_err();
        assert!(err.contains("--insecure"), "{err}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        config::write(&path, &c, None).unwrap();
        let from_file = run_config(
            &run(&["run", "--config", path.to_str().unwrap()]),
            None,
            &mut std::io::empty(),
        )
        .unwrap();
        assert_eq!(from_file, c);
        // No flags at all: the default config.
        let from_default = run_config(&run(&["run"]), Some(path), &mut std::io::empty()).unwrap();
        assert_eq!(from_default, c);
        assert!(run_config(&run(&["run"]), None, &mut std::io::empty()).is_err());
    }

    /// The token need not be an argument, where it would sit in the process
    /// list and the shell history: a file, or stdin.
    #[test]
    fn the_token_can_come_from_a_file_or_stdin_instead_of_the_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, "from-a-file\n").unwrap();
        let path = file.to_str().unwrap();

        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token-file",
            path,
            "--user",
        ]);
        let plan = install_plan(&a, &env(false, None), uid_1000, &mut std::io::empty()).unwrap();
        assert_eq!(
            plan.config.token, "from-a-file",
            "the line ending is not the token"
        );

        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token-file",
            "-",
            "--user",
        ]);
        let plan =
            install_plan(&a, &env(false, None), uid_1000, &mut &b"from-stdin\r\n"[..]).unwrap();
        assert_eq!(plan.config.token, "from-stdin");

        let run = match parse(&["run", "--hub", "https://h.example", "--token-file", "-"])
            .unwrap()
            .command
        {
            Command::Run(a) => a,
            other => panic!("{other:?}"),
        };
        let c = run_config(&run, None, &mut &b"piped\n"[..]).unwrap();
        assert_eq!(c.token, "piped");

        let a = install_args(&[
            "install",
            "--hub",
            "https://hub.example",
            "--token-file",
            "-",
            "--user",
        ]);
        assert!(
            install_plan(&a, &env(false, None), uid_1000, &mut std::io::empty()).is_err(),
            "an empty token is refused"
        );
        assert!(read_token(
            None,
            Some(&dir.path().join("missing")),
            &mut std::io::empty()
        )
        .is_err());
    }

    #[test]
    fn install_needs_exactly_one_token_source() {
        assert!(parse(&["install", "--hub", "https://h"]).is_err());
        assert!(parse(&[
            "install",
            "--hub",
            "https://h",
            "--token",
            "t",
            "--token-file",
            "-"
        ])
        .is_err());
        assert!(parse(&[
            "run",
            "--hub",
            "https://h",
            "--token",
            "t",
            "--token-file",
            "-"
        ])
        .is_err());
    }

    #[test]
    fn run_rejects_half_a_hub() {
        assert!(parse(&["run", "--hub", "https://h.example"]).is_err());
        assert!(parse(&["run", "--token", "t"]).is_err());
        assert!(parse(&[
            "run",
            "--config",
            "/c",
            "--hub",
            "https://h",
            "--token",
            "t"
        ])
        .is_err());
    }
}
