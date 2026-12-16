//! Detector 5: a host fleet cannot reach. It says WHY, from what the last
//! probe left on the host row (`last_probe_error_code`, `last_probe_error`),
//! and where the cause is something fleet can mend, offers the fix:
//!
//! | cause          | read from                                   | fix                                   |
//! |----------------|---------------------------------------------|---------------------------------------|
//! | agent_offline  | `E_AGENT_OFFLINE`                           | restart `fleet-agent` over SSH: Safe, automatic (needs an `ssh_alias`; none for an agent that never connected) |
//! | agent_protocol | `E_AGENT_PROTOCOL`                          | none (the agent is connected; update it) |
//! | agent_dropping | `E_AGENT_PROTOCOL` "ended mid-request"      | none (the agent crashes or the path resets it) |
//! | dns            | ssh "Could not resolve hostname"            | none                                  |
//! | timeout        | `E_SSH_TIMEOUT`, ssh "connect to host …"    | none                                  |
//! | refused        | ssh "Connection refused"                    | none                                  |
//! | handshake      | ssh `kex_exchange_identification`           | none                                  |
//! | auth           | ssh "Permission denied (…)"                 | none                                  |
//! | host_key       | ssh "Host key verification failed."         | none (a person checks the key)        |
//! | host_key_changed | the same, under ssh's CHANGED banner      | none (fleet never accepts a changed key) |
//! | unknown        | anything else                               | none                                  |
//!
//! **VPN.** A host whose address is a private one ([`private_net`]: RFC 1918,
//! the CGNAT range Tailscale and WireGuard meshes use, a unique-local IPv6
//! address, a `.ts.net` / `.lan` / `.local` / `.internal` name; a bare name
//! says nothing, every ssh config alias is one) is reachable only over a VPN
//! or the hub's own network. When such a host times out or its name stops
//! resolving, the finding says so: the usual cause is the tunnel, not the
//! host. A host the hub reaches through a ProxyJump / ProxyCommand gets no
//! such hint: the failure may be the jump's. Fleet does not bring a VPN up.
//!
//! The ssh cause is read from the kind the probe already named in the
//! stored message (`ssh_diag::failure_line`: `"<kind summary>: <ssh's last
//! line>"`), and from ssh's own wording only for a message of another path.
//!
//! A host is reported once it has not answered for [`GRACE_SECS`]
//! ([`AGENT_GRACE_SECS`] for an agent host, which redials by itself after a
//! hub restart), so one missed probe opens nothing. The silence is the one
//! this process observed (`auto_restore::observed_silence`): the time the
//! hub itself was off or asleep is not the host's. Hidden hosts and `local`
//! are never reported.
//!
//! Its own detector id (not a `host.*` variant): a fix's re-scan clears the
//! rows of its detector that were not found again, and `host_stale` cannot
//! judge an unreachable host.

use super::{Finding, FindingBody, Fix, FixPlan, Safety, ScanCx, Severity};
use crate::ipc_error::codes;
use crate::ssh_diag::classify::{connect_failure_kind, SshFailureKind};
use crate::store::HostRow;

/// How long a host must have been silent before it is reported.
pub const GRACE_SECS: i64 = 180;
/// The same for an agent host: its agent redials by itself, and a hub
/// restart disconnects every agent for a moment.
pub const AGENT_GRACE_SECS: i64 = 300;

pub const KIND: &str = "host_unreachable";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    AgentOffline,
    /// The agent is connected and answers with a frame this hub cannot
    /// read (`E_AGENT_PROTOCOL`): a version skew, not an absent agent.
    AgentProtocol,
    /// The agent's connection ended while a probe was in flight
    /// (`registry::lost_mid_request`): a crash or a path that resets, not
    /// a version skew (review w22-4).
    AgentDropping,
    Dns,
    Timeout,
    Refused,
    Handshake,
    Auth,
    HostKey,
    HostKeyChanged,
    Unknown,
}

impl Cause {
    pub fn as_str(self) -> &'static str {
        match self {
            Cause::AgentOffline => "agent_offline",
            Cause::AgentProtocol => "agent_protocol",
            Cause::AgentDropping => "agent_dropping",
            Cause::Dns => "dns",
            Cause::Timeout => "timeout",
            Cause::Refused => "refused",
            Cause::Handshake => "handshake",
            Cause::Auth => "auth",
            Cause::HostKey => "host_key",
            Cause::HostKeyChanged => "host_key_changed",
            Cause::Unknown => "unknown",
        }
    }
}

/// ssh's own wording anywhere in a stored probe message: the message is a
/// bounded copy of the error's, so ssh's line may carry a prefix.
fn ssh_kind(message: &str) -> Option<SshFailureKind> {
    const STARTS: &[&str] = &[
        "ssh: ",
        "kex_exchange_identification:",
        "Host key verification failed.",
        "Permission denied (",
        "Connection closed by ",
    ];
    // The whole text first: a changed host key is told apart from an
    // unknown one by ssh's banner, lines above its last one.
    connect_failure_kind(message).or_else(|| {
        message.lines().rev().find_map(|line| {
            STARTS
                .iter()
                .filter_map(|s| line.find(s))
                .min()
                .and_then(|at| connect_failure_kind(&line[at..]))
        })
    })
}

/// The kind the probe itself named: its stored message opens with the
/// kind's summary (`ssh_diag::failure_line`), and carries only ssh's LAST
/// line after it, so ssh's wording alone cannot tell a changed key from an
/// unknown one, or a failed ProxyJump from a dropped handshake (w05-1).
fn stored_kind(message: &str) -> Option<SshFailureKind> {
    use SshFailureKind::*;
    [
        HostKeyChanged,
        HostKeyUnknown,
        AuthDenied,
        DnsFail,
        Refused,
        Timeout,
        Handshake,
    ]
    .into_iter()
    .filter_map(|k| message.find(k.summary()).map(|at| (at, k)))
    .min_by_key(|(at, _)| *at)
    .map(|(_, k)| k)
}

/// PURE: why the last probe of a host failed.
pub fn cause(transport: &str, code: Option<&str>, message: Option<&str>) -> Cause {
    let code = code.unwrap_or_default();
    if code == codes::E_AGENT_OFFLINE {
        return Cause::AgentOffline;
    }
    if code == codes::E_AGENT_PROTOCOL {
        // `lost_mid_request`: the connection went, the frames were fine.
        if message.is_some_and(|m| m.contains("ended mid-request")) {
            return Cause::AgentDropping;
        }
        return Cause::AgentProtocol;
    }
    match message.and_then(|m| stored_kind(m).or_else(|| ssh_kind(m))) {
        Some(SshFailureKind::DnsFail) => Cause::Dns,
        Some(SshFailureKind::Timeout) => Cause::Timeout,
        Some(SshFailureKind::Refused) => Cause::Refused,
        Some(SshFailureKind::Handshake) => Cause::Handshake,
        Some(SshFailureKind::AuthDenied) => Cause::Auth,
        Some(SshFailureKind::HostKeyUnknown) => Cause::HostKey,
        Some(SshFailureKind::HostKeyChanged) => Cause::HostKeyChanged,
        _ if code == codes::E_SSH_TIMEOUT => Cause::Timeout,
        // An agent host with no error on its row has simply no agent.
        _ if transport == "agent" && code.is_empty() => Cause::AgentOffline,
        _ => Cause::Unknown,
    }
}

/// PURE: what kind of private address `address` (an IP literal or a name)
/// is, `None` for a public one. A host with such an address is reachable
/// only over a VPN or from its own network.
pub fn private_net(address: &str) -> Option<&'static str> {
    use std::net::IpAddr;
    let a = address.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = a.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                if o[0] == 100 && (64..128).contains(&o[1]) {
                    Some(
                        "an address in 100.64.0.0/10, the range Tailscale and other VPN meshes use",
                    )
                } else if v4.is_private() {
                    Some("a private network address")
                } else if v4.is_link_local() {
                    Some("a link-local address")
                } else {
                    None
                }
            }
            IpAddr::V6(v6) => {
                let first = v6.segments()[0];
                if first & 0xfe00 == 0xfc00 {
                    Some("a unique-local IPv6 address, as VPN meshes hand out")
                } else if first & 0xffc0 == 0xfe80 {
                    Some("a link-local address")
                } else {
                    None
                }
            }
        };
    }
    let name = a.trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    if name.ends_with(".ts.net") {
        return Some("a Tailscale name");
    }
    const PRIVATE_SUFFIXES: &[&str] = &[
        ".lan",
        ".local",
        ".internal",
        ".home.arpa",
        ".localdomain",
        ".intranet",
        ".corp",
        ".vpn",
        ".wg",
    ];
    if PRIVATE_SUFFIXES.iter().any(|s| name.ends_with(s)) {
        return Some("a name only a private network resolves");
    }
    None
}

fn ago(secs: i64) -> String {
    match secs.max(0) {
        s if s < 120 => format!("{s} s"),
        s if s < 7200 => format!("{} min", s / 60),
        s if s < 172_800 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86_400),
    }
}

/// The script the agent restart runs over SSH: the user unit where systemd
/// runs it, the LaunchAgent on a Mac. It prints `restarted`, or why not.
pub const RESTART_AGENT_SCRIPT: &str = "\
export XDG_RUNTIME_DIR=\"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}\"; \
if command -v systemctl >/dev/null 2>&1 && systemctl --user cat fleet-agent.service >/dev/null 2>&1; then \
systemctl --user restart fleet-agent.service && echo restarted; \
elif [ \"$(uname)\" = Darwin ] && launchctl print \"gui/$(id -u)/sk.rlt.fleet-agent\" >/dev/null 2>&1; then \
launchctl kickstart -k \"gui/$(id -u)/sk.rlt.fleet-agent\" && echo restarted; \
else echo 'no fleet-agent service here: it was started by hand (fleet-agent run), start it again on the host'; fi";

fn restart_agent(alias: &str) -> Fix {
    Fix {
        summary: format!("Restart the fleet agent on {alias}"),
        changes: vec![format!(
            "Signs in to {alias} over SSH and restarts its fleet-agent service (the systemd user \
             unit, or the LaunchAgent on a Mac). The sessions there keep running: the agent only \
             carries fleet's calls to them."
        )],
        safety: Safety::Safe,
        reversible: true,
        auto: true,
        plan: FixPlan::RestartAgent {
            host: alias.to_string(),
        },
    }
}

/// `ssh_alias`: the name the hub's ssh config knows the host by (what a
/// person types after `ssh`); `never`: the host has never answered.
fn explain(
    alias: &str,
    c: Cause,
    net: Option<&str>,
    address: Option<&str>,
    ssh_alias: Option<&str>,
    never: bool,
) -> String {
    let at = address.unwrap_or(alias);
    let ssh = ssh_alias.is_some();
    let dest = ssh_alias.unwrap_or(alias);
    let vpn = |what: &str| match net {
        Some(kind) => format!(
            " {alias} is reached at {at}, {kind}: fleet gets there only over a VPN or its own \
             network, so {what} usually means the VPN (WireGuard, Tailscale) is down on the hub's \
             side or on {alias}. Bring it up and the host comes back by itself; fleet does not \
             start a VPN."
        ),
        None => String::new(),
    };
    match c {
        Cause::AgentOffline if never => format!(
            "{alias} is set to talk to fleet through a fleet-agent, and no agent has ever \
             connected for it. Install the agent on {alias} (`install_agent`, or Hosts → \
             {alias} → Install agent), or start it there by hand (`fleet-agent run`). Fleet \
             restarts nothing on a host whose agent it has never seen."
        ),
        Cause::AgentProtocol => format!(
            "{alias}'s fleet-agent is connected, but it answers in a way this hub cannot read. \
             That is usually a version skew between the agent and the hub: update the agent on \
             {alias} to the hub's version. Restarting it brings the same binary back, so fleet \
             does not."
        ),
        Cause::AgentDropping => format!(
            "{alias}'s fleet-agent connects, but its connection keeps dropping in the middle \
             of the hub's requests. Either the agent crashes while answering (look at its log \
             on {alias}: `journalctl --user -u fleet-agent`), or something on the network path \
             resets the connection (a proxy, a NAT or VPN timeout)."
        ),
        Cause::AgentOffline => {
            let way_in = if ssh {
                "Fleet can still sign in over SSH and restart the agent.".to_string()
            } else {
                format!(
                    "Fleet has no SSH way in to {alias}: on the host, run `systemctl --user \
                     restart fleet-agent` (or start `fleet-agent run` again)."
                )
            };
            format!(
                "{alias} talks to fleet through its fleet-agent, and that agent is not \
                 connected. The machine may be off or asleep, have no network, or the agent may \
                 have stopped. Its sessions keep running where they are; fleet just cannot see \
                 or steer them. {way_in}"
            )
        }
        Cause::Dns => format!(
            "The name fleet signs in to {alias} with ({at}) does not resolve from where the hub \
             runs.{} Otherwise check the HostName in the hub's ssh config and its DNS.",
            vpn("a name that stops resolving")
        ),
        Cause::Timeout => format!(
            "{alias} does not answer: the connection times out or has no route. The machine may \
             be off or asleep, or the network between the hub and it is down.{}",
            vpn("a timeout")
        ),
        Cause::Refused => format!(
            "{alias} is up and answers, but nothing accepts SSH there: its sshd is stopped or \
             listens on another port than the hub's ssh config says. Start sshd on {alias} \
             (`sudo systemctl start ssh`), or correct the Port."
        ),
        Cause::Handshake => format!(
            "{alias}'s sshd closes the connection before sign-in. That is the host turning \
             connections away: too many at once (MaxStartups), a ban (fail2ban) after failed \
             tries, or an sshd that is restarting. It usually passes; if not, look at sshd's log \
             on {alias}."
        ),
        Cause::Auth => format!(
            "{alias} refuses the hub's SSH key. The key was removed from \
             `~/.ssh/authorized_keys` there, or the hub signs in as the wrong user. Add the hub's \
             public key on {alias} again; fleet cannot do that without a way in."
        ),
        Cause::HostKey => format!(
            "The hub has never recorded {alias}'s SSH host key under the name it now uses, so \
             ssh will not connect. Check the key and accept it once on the hub: `ssh {dest}` \
             asks for it, or add it with `ssh-keyscan -H` for the name and port the hub's ssh \
             config gives {dest}."
        ),
        Cause::HostKeyChanged => format!(
            "{alias}'s SSH host key is not the one the hub recorded. After a reinstall that is \
             expected; otherwise something else answers at that address. Fleet never accepts a \
             changed key by itself: check it, then remove the old one on the hub (`ssh-keygen -R` \
             with the name the hub's ssh config gives {dest}, as `[name]:port` when the port is \
             not 22) and connect again with `ssh {dest}`."
        ),
        Cause::Unknown => format!(
            "Fleet cannot reach {alias}, and the error is not one it recognises. The evidence \
             below has ssh's own words."
        ),
    }
}

fn address_of<'a>(cx: &'a ScanCx, h: &'a HostRow) -> Option<&'a str> {
    cx.host_addresses
        .iter()
        .find(|(a, _)| a == &h.alias)
        .map(|(_, addr)| addr.as_str())
}

pub fn scan(cx: &ScanCx) -> Vec<Finding> {
    let mut out = Vec::new();
    for h in &cx.hosts {
        if h.hidden || h.alias == crate::service::projects::LOCAL_HOST {
            continue;
        }
        // The health rows carry the live agents: an agent that just
        // connected is reachable before the next probe writes the row.
        let reachable = cx
            .health
            .iter()
            .find(|r| r.alias == h.alias)
            .map_or(h.reachable, |r| r.reachable);
        if reachable {
            continue;
        }
        let agent = h.transport == "agent";
        let silent_for = h.last_reachable_at.map(|t| cx.now - t);
        let grace = if agent { AGENT_GRACE_SECS } else { GRACE_SECS };
        // The grace runs on the silence this process observed (w05-3): the
        // row's `last_reachable_at` also counts the time the hub itself was
        // off or asleep, after which every host would have none.
        let down_since = cx
            .host_down_since
            .iter()
            .find(|(a, _)| a == &h.alias)
            .map(|(_, t)| *t);
        let observed =
            crate::service::auto_restore::observed_silence(h.last_reachable_at, down_since, cx.now);
        // Never answered: nothing to wait for, but only once it was probed.
        match observed {
            Some(s) if s < grace => continue,
            None if h.last_pinged_at.is_none() => continue,
            _ => {}
        }
        let alias = h.alias.as_str();
        let c = cause(
            &h.transport,
            h.last_probe_error_code.as_deref(),
            h.last_probe_error.as_deref(),
        );
        let address = address_of(cx, h);
        // An agent dials out: where the hub would SSH to says nothing about
        // why the agent is gone.
        // Nor does the address of a host behind a jump: its timeout may be
        // the bastion's (w05-8).
        let net = address
            .filter(|_| matches!(c, Cause::Dns | Cause::Timeout))
            .filter(|_| !cx.proxied_hosts.iter().any(|a| a == &h.alias))
            .and_then(private_net);
        let ssh_alias = h.ssh_alias.as_deref().filter(|a| !a.is_empty());
        let has_ssh = ssh_alias.is_some();
        // An agent that never connected was never installed (or only ever
        // run by hand): there is no service to restart (w05-4).
        let never = h.last_reachable_at.is_none();
        let fix = (c == Cause::AgentOffline && has_ssh && !never).then(|| restart_agent(alias));
        let mut evidence = vec![format!("cause: {}", c.as_str())];
        evidence.push(match silent_for {
            Some(s) => format!("{alias} last answered {} ago", ago(s)),
            None => format!("{alias} has never answered"),
        });
        if let Some(code) = h.last_probe_error_code.as_deref() {
            evidence.push(format!(
                "the last probe failed with {code}: {}",
                h.last_probe_error.as_deref().unwrap_or("").trim()
            ));
        }
        if let Some(kind) = net {
            evidence.push(format!("vpn: {} is {kind}", address.unwrap_or(alias)));
        }
        let title = match (c, net) {
            (Cause::AgentOffline, _) if never => {
                format!("{alias}'s fleet agent has never connected")
            }
            (Cause::AgentOffline, _) => format!("{alias}'s fleet agent is not connected"),
            (Cause::AgentProtocol, _) => {
                format!("{alias}'s fleet agent answers in a way this hub cannot read")
            }
            (Cause::AgentDropping, _) => {
                format!("{alias}'s fleet agent connection drops during requests")
            }
            (Cause::Dns | Cause::Timeout, Some(_)) => {
                format!("{alias} is unreachable: its VPN or private network looks down")
            }
            (Cause::Dns, None) => format!("{alias} is unreachable: its name does not resolve"),
            (Cause::Timeout, None) => format!("{alias} is unreachable: it does not answer"),
            (Cause::Refused, _) => format!("{alias} is unreachable: SSH is refused"),
            (Cause::Handshake, _) => {
                format!("{alias} is unreachable: its sshd drops the connection")
            }
            (Cause::Auth, _) => format!("{alias} is unreachable: it refuses the hub's SSH key"),
            (Cause::HostKey, _) => {
                format!("{alias} is unreachable: its SSH host key is not verified")
            }
            (Cause::HostKeyChanged, _) => {
                format!("{alias} is unreachable: its SSH host key changed")
            }
            (Cause::Unknown, _) => format!("{alias} is unreachable"),
        };
        out.push(Finding {
            kind: KIND.to_string(),
            subject: format!("host:{alias}"),
            host_alias: Some(alias.to_string()),
            severity: Severity::Blocking,
            body: FindingBody {
                title,
                explanation: explain(alias, c, net, address, ssh_alias, never),
                evidence,
                fix,
                action: None,
            },
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::health::HostHealthRow;
    use crate::store::Store;

    const NOW: i64 = 10_000;

    /// A host that last answered `silent` seconds ago and whose last probe
    /// failed with `(code, message)`.
    fn down(alias: &str, transport: &str, silent: i64, err: Option<(&str, &str)>) -> ScanCx {
        let s = Store::open_in_memory().unwrap();
        s.insert_host(alias, Some(alias)).unwrap();
        let mut h = s
            .list_hosts()
            .unwrap()
            .into_iter()
            .find(|h| h.alias == alias)
            .unwrap();
        h.transport = transport.into();
        h.reachable = false;
        h.last_pinged_at = Some(NOW);
        h.last_reachable_at = Some(NOW - silent);
        h.last_probe_error_code = err.map(|e| e.0.to_string());
        h.last_probe_error = err.map(|e| e.1.to_string());
        ScanCx {
            now: NOW,
            health: vec![HostHealthRow {
                alias: alias.into(),
                reachable: false,
                ..Default::default()
            }],
            hosts: vec![h],
            // Watched failing since its last answer.
            host_down_since: vec![(alias.into(), NOW - silent)],
            ..Default::default()
        }
    }

    /// Review w05-1: the probe stores `failure_line`'s text, which names the
    /// kind and keeps only ssh's last line.
    #[test]
    fn the_cause_is_read_from_the_kind_the_probe_stored() {
        use crate::ssh_diag::failure_line;
        let stored = |stderr: &str| {
            let line = failure_line(Some(255), stderr).unwrap();
            cause("ssh", Some("E_SSH"), Some(&line))
        };
        // A changed key is not an unknown one: the banner is not stored.
        assert_eq!(
            stored(
                "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                 @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                 @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                 Host key verification failed.\n"
            ),
            Cause::HostKeyChanged
        );
        assert_eq!(stored("Host key verification failed.\n"), Cause::HostKey);
        // A ProxyJump whose jump timed out is a timeout, not sshd dropping
        // the connection.
        assert_eq!(
            stored(
                "ssh: connect to host bastion port 22: Connection timed out\n\
                 Connection closed by UNKNOWN port 65535\n"
            ),
            Cause::Timeout
        );
        assert_eq!(
            stored("Connection reset by 203.0.113.7 port 22\n"),
            Cause::Handshake
        );
        assert_eq!(
            stored("Connection to 203.0.113.7 port 22 timed out\n"),
            Cause::Timeout
        );
        assert_eq!(
            stored("me@box: Permission denied (publickey).\n"),
            Cause::Auth
        );
    }

    /// Review w05-5: the agent is connected; restarting it changes nothing.
    #[test]
    fn an_agent_that_answers_unreadably_is_not_called_offline_nor_restarted() {
        let c = down(
            "mefistos",
            "agent",
            900,
            Some(("E_AGENT_PROTOCOL", "unexpected frame")),
        );
        let f = only(&c);
        assert!(f
            .body
            .evidence
            .contains(&"cause: agent_protocol".to_string()));
        assert!(f.body.title.contains("cannot read"), "{}", f.body.title);
        assert!(f.body.explanation.contains("update the agent"));
        assert!(f.body.fix.is_none());
    }

    /// Review w05-3: the hub was off or asleep; the host row's last answer
    /// is hours old, but this process has watched it fail for a minute.
    #[test]
    fn the_time_the_hub_itself_was_away_is_not_the_hosts_silence() {
        let err = Some(("E_SSH_TIMEOUT", "ssh timed out"));
        let mut c = down("h1", "ssh", 32_400, err);
        c.host_down_since = vec![("h1".into(), NOW - 60)];
        assert!(scan(&c).is_empty(), "inside the grace");
        // Not seen failing by this process at all yet.
        c.host_down_since.clear();
        assert!(scan(&c).is_empty(), "not watched yet");
        c.host_down_since = vec![("h1".into(), NOW - GRACE_SECS)];
        let f = only(&c);
        // The evidence still says when it last answered.
        assert!(f.body.evidence.iter().any(|e| e.contains("9 h ago")));
    }

    /// Review w05-4: an agent host whose agent never connected has no
    /// service to restart.
    #[test]
    fn an_agent_that_never_connected_is_to_be_installed_not_restarted() {
        let mut c = down("h1", "agent", 900, Some(("E_AGENT_OFFLINE", "x")));
        c.hosts[0].last_reachable_at = None;
        let f = only(&c);
        assert!(f.body.fix.is_none());
        assert!(f.body.title.contains("never connected"), "{}", f.body.title);
        assert!(f.body.explanation.contains("install_agent"));
    }

    /// Review w05-8: the timeout of a host behind a bastion may be the
    /// bastion's.
    #[test]
    fn a_host_behind_a_jump_gets_no_vpn_hint() {
        let mut c = down(
            "mac",
            "ssh",
            900,
            Some(("E_SSH", "host unreachable (timeout / no route): x")),
        );
        c.host_addresses = vec![("mac".into(), "10.8.0.5".into())];
        assert!(only(&c).body.title.contains("VPN"));
        c.proxied_hosts = vec!["mac".into()];
        let f = only(&c);
        assert!(!f.body.title.contains("VPN"), "{}", f.body.title);
        assert!(!f.body.explanation.contains("WireGuard"));
    }

    /// Review w05-8: the key advice names the ssh alias and no control the
    /// app does not have.
    #[test]
    fn the_host_key_advice_names_the_ssh_alias() {
        for c in [Cause::HostKey, Cause::HostKeyChanged] {
            let said = explain("box", c, None, Some("10.8.0.5"), Some("box-ext"), false);
            assert!(said.contains("ssh box-ext"), "{said}");
            assert!(!said.contains("Verify host key"), "{said}");
            assert!(!said.contains("-R 10.8.0.5"), "{said}");
        }
    }

    fn only(cx: &ScanCx) -> Finding {
        let mut f = scan(cx);
        assert_eq!(f.len(), 1, "{f:?}");
        f.remove(0)
    }

    #[test]
    fn the_cause_is_read_from_the_probes_code_and_sshs_own_words() {
        let ssh = |m: &str| cause("ssh", Some("E_SSH"), Some(m));
        assert_eq!(
            ssh("ssh: Could not resolve hostname mefistos: Name or service not known"),
            Cause::Dns
        );
        assert_eq!(
            ssh("ssh: connect to host 10.8.0.5 port 22: Connection timed out"),
            Cause::Timeout
        );
        assert_eq!(
            ssh("ssh: connect to host 10.8.0.5 port 22: No route to host"),
            Cause::Timeout
        );
        assert_eq!(
            ssh("ssh: connect to host box port 22: Connection refused"),
            Cause::Refused
        );
        assert_eq!(
            ssh("kex_exchange_identification: Connection closed by remote host"),
            Cause::Handshake
        );
        assert_eq!(
            ssh("me@box: Permission denied (publickey,password)."),
            Cause::Auth
        );
        assert_eq!(ssh("Host key verification failed."), Cause::HostKey);
        assert_eq!(
            ssh("@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nHost key verification failed."),
            Cause::HostKeyChanged
        );
        // The stored message is the error's, so ssh's line may be prefixed.
        assert_eq!(
            ssh("probe of box failed: ssh: Could not resolve hostname box: nodename nor servname provided"),
            Cause::Dns
        );
        assert_eq!(ssh("exit status 255"), Cause::Unknown);
        assert_eq!(
            cause("ssh", Some("E_SSH_TIMEOUT"), Some("ssh timed out")),
            Cause::Timeout
        );
        assert_eq!(
            cause(
                "agent",
                Some("E_AGENT_OFFLINE"),
                Some("no fleet-agent is connected for host mefistos")
            ),
            Cause::AgentOffline
        );
        assert_eq!(cause("agent", None, None), Cause::AgentOffline);
        assert_eq!(cause("ssh", None, None), Cause::Unknown);
    }

    #[test]
    fn a_private_address_is_told_from_a_public_one() {
        for a in [
            "10.8.0.5",
            "192.168.13.113",
            "172.20.1.1",
            "100.101.102.103",
            "fd7a:115c:a1e0::1",
            "[fd00::2]",
            "box.tailnet-1234.ts.net",
            "nas.lan",
            "printer.local",
            "db.internal.",
        ] {
            assert!(private_net(a).is_some(), "{a}");
        }
        for a in [
            "203.0.113.7",
            "100.63.0.1",
            "100.128.0.1",
            "172.32.0.1",
            "2001:db8::1",
            "fleet.rlt.sk",
            "discovery.rlt.sk",
            // A bare alias says nothing: every ssh config alias is one.
            "mefistos",
            "",
        ] {
            assert_eq!(private_net(a), None, "{a}");
        }
        assert!(private_net("100.64.0.1").unwrap().contains("Tailscale"));
    }

    #[test]
    fn an_agent_host_whose_agent_is_gone_is_restarted_over_ssh_by_itself() {
        // 2026-12-09: mefistos' agent had been gone for a day
        // (E_AGENT_OFFLINE) and nothing said so outside the Hosts page.
        let c = down(
            "mefistos",
            "agent",
            90_000,
            Some((
                "E_AGENT_OFFLINE",
                "no fleet-agent is connected for host mefistos",
            )),
        );
        let f = only(&c);
        assert_eq!(f.kind, "host_unreachable");
        assert_eq!(f.subject, "host:mefistos");
        assert_eq!(f.severity, Severity::Blocking);
        assert!(
            f.body.title.contains("agent is not connected"),
            "{}",
            f.body.title
        );
        assert!(
            f.body
                .evidence
                .contains(&"cause: agent_offline".to_string()),
            "{:?}",
            f.body.evidence
        );
        assert!(f.body.evidence.iter().any(|e| e.contains("25 h ago")));
        let fix = f.body.fix.unwrap();
        assert_eq!((fix.safety, fix.auto), (Safety::Safe, true));
        assert_eq!(
            fix.plan,
            FixPlan::RestartAgent {
                host: "mefistos".into()
            }
        );
    }

    #[test]
    fn an_agent_host_without_an_ssh_way_in_gets_the_command_instead() {
        let mut c = down("trn", "agent", 90_000, Some(("E_AGENT_OFFLINE", "x")));
        c.hosts[0].ssh_alias = None;
        let f = only(&c);
        assert!(f.body.fix.is_none());
        assert!(
            f.body
                .explanation
                .contains("systemctl --user restart fleet-agent"),
            "{}",
            f.body.explanation
        );
    }

    #[test]
    fn a_timeout_to_a_private_address_points_at_the_vpn() {
        let mut c = down(
            "mac",
            "ssh",
            900,
            Some((
                "E_SSH",
                "ssh: connect to host 10.8.0.5 port 22: Connection timed out",
            )),
        );
        // Without the address the finding is a plain timeout.
        let plain = only(&c);
        assert_eq!(plain.body.title, "mac is unreachable: it does not answer");
        assert!(
            !plain.body.explanation.contains("VPN"),
            "{}",
            plain.body.explanation
        );

        c.host_addresses = vec![("mac".into(), "10.8.0.5".into())];
        let f = only(&c);
        assert!(f.body.title.contains("VPN"), "{}", f.body.title);
        assert!(
            f.body.explanation.contains("WireGuard"),
            "{}",
            f.body.explanation
        );
        assert!(
            f.body.explanation.contains("fleet does not start a VPN"),
            "{}",
            f.body.explanation
        );
        assert!(
            f.body
                .evidence
                .iter()
                .any(|e| e.starts_with("vpn: 10.8.0.5 is a private network address")),
            "{:?}",
            f.body.evidence
        );
        assert!(f.body.fix.is_none(), "fleet brings no VPN up");

        // A public address that times out is just a host that is down.
        c.host_addresses = vec![("mac".into(), "203.0.113.7".into())];
        assert!(!only(&c).body.title.contains("VPN"));
        // And a refused connection got through: no tunnel is down.
        c.host_addresses = vec![("mac".into(), "10.8.0.5".into())];
        c.hosts[0].last_probe_error =
            Some("ssh: connect to host 10.8.0.5 port 22: Connection refused".into());
        let f = only(&c);
        assert!(!f.body.title.contains("VPN"), "{}", f.body.title);
        assert!(!f.body.evidence.iter().any(|e| e.starts_with("vpn:")));
    }

    #[test]
    fn a_host_is_given_time_before_it_is_reported() {
        let err = Some(("E_SSH_TIMEOUT", "ssh timed out"));
        assert!(scan(&down("h1", "ssh", GRACE_SECS - 1, err)).is_empty());
        assert_eq!(scan(&down("h1", "ssh", GRACE_SECS, err)).len(), 1);
        // A hub restart drops every agent for a moment.
        let off = Some(("E_AGENT_OFFLINE", "x"));
        assert!(scan(&down("h1", "agent", AGENT_GRACE_SECS - 1, off)).is_empty());
        assert_eq!(scan(&down("h1", "agent", AGENT_GRACE_SECS, off)).len(), 1);
    }

    #[test]
    fn reachable_hidden_local_and_never_probed_hosts_are_not_reported() {
        let err = Some(("E_SSH_TIMEOUT", "ssh timed out"));
        let mut c = down("h1", "ssh", 900, err);
        // The health row carries a live agent the host row has not caught
        // up with yet.
        c.health[0].reachable = true;
        assert!(scan(&c).is_empty(), "reachable");

        let mut c = down("h1", "ssh", 900, err);
        c.hosts[0].hidden = true;
        assert!(scan(&c).is_empty(), "hidden");

        let c = down(crate::service::projects::LOCAL_HOST, "ssh", 900, err);
        assert!(scan(&c).is_empty(), "local");

        let mut c = down("h1", "ssh", 900, None);
        c.hosts[0].last_reachable_at = None;
        c.hosts[0].last_pinged_at = None;
        assert!(scan(&c).is_empty(), "never probed");
        // Probed and never answered: reported at once.
        c.hosts[0].last_pinged_at = Some(NOW);
        let f = only(&c);
        assert!(f
            .body
            .evidence
            .iter()
            .any(|e| e.contains("has never answered")));
    }

    /// Review w22-4: a connection lost mid-probe is not a version skew.
    #[test]
    fn a_connection_lost_mid_request_is_not_a_version_skew() {
        let lost = crate::agent::registry::lost_mid_request("h");
        assert_eq!(
            cause("agent", Some(&lost.code), Some(&lost.message)),
            Cause::AgentDropping
        );
        assert_eq!(
            cause("agent", Some(codes::E_AGENT_PROTOCOL), Some("bad frame")),
            Cause::AgentProtocol
        );
    }

    #[test]
    fn every_cause_has_words_a_person_can_act_on() {
        for c in [
            Cause::AgentOffline,
            Cause::AgentProtocol,
            Cause::AgentDropping,
            Cause::Dns,
            Cause::Timeout,
            Cause::Refused,
            Cause::Handshake,
            Cause::Auth,
            Cause::HostKey,
            Cause::HostKeyChanged,
            Cause::Unknown,
        ] {
            let said = explain("box", c, None, Some("box.example"), Some("box"), false);
            assert!(said.contains("box"), "{c:?}: {said}");
            assert!(said.len() > 60, "{c:?}: {said}");
        }
    }

    #[test]
    fn the_restart_script_restarts_only_a_service_and_says_so() {
        // The executor reads `restarted` on a line of its own.
        assert!(RESTART_AGENT_SCRIPT
            .contains("systemctl --user restart fleet-agent.service && echo restarted"));
        assert!(RESTART_AGENT_SCRIPT.contains("launchctl kickstart -k"));
        // Never `pkill`: an agent run by hand is not restarted blind.
        assert!(
            !RESTART_AGENT_SCRIPT.contains("kill "),
            "{RESTART_AGENT_SCRIPT}"
        );
    }
}
