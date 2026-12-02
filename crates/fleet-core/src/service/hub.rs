//! Where the hub is reachable, as every host must be told: the base URL its
//! hooks and MCP entry point at. Loopback + reverse tunnel on the desktop;
//! a public URL on a `fleet-hub` daemon (no tunnels then).

use crate::ipc_error::{codes, IpcError};
use crate::store::Store;
use std::sync::atomic::{AtomicBool, Ordering};

pub const SETTING_BIND: &str = "hub.bind";
pub const SETTING_PUBLIC_URL: &str = "hub.public_url";
pub const SETTING_ALLOWED_HOSTS: &str = "hub.allowed_hosts";
pub const SETTING_LOCAL_HOST: &str = "hub.local_host";
/// Written by `fleet-hub` only: whether a plaintext routable bind is allowed
/// — that is, whether this daemon may *serve* in the clear.
///
/// **Not the desktop's key.** The desktop has its own plaintext opt-in,
/// `hub.client_plaintext_token` (`src-tauri/src/backend/mod.rs`'s
/// `ALLOW_PLAINTEXT_KEY`), and it answers the opposite question: whether this
/// *client* may send its own token in the clear. They were once the same
/// string, so a `state.db` copied between a daemon and a desktop carried one
/// decision into the other; the desktop reads its own name and no fallback.
pub const SETTING_ALLOW_PLAINTEXT: &str = "hub.allow_plaintext";
/// Written by `fleet-hub` only: how the daemon terminates TLS itself —
/// `off` (a proxy in front) or `cert` (an operator-supplied PEM pair).
pub const SETTING_TLS: &str = "hub.tls";
/// Written by `fleet-hub` only: the PEM certificate chain for `hub.tls=cert`.
pub const SETTING_TLS_CERT: &str = "hub.tls_cert";
/// Written by `fleet-hub` only: the PEM private key for `hub.tls=cert`.
pub const SETTING_TLS_KEY: &str = "hub.tls_key";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubBase {
    /// `http://127.0.0.1:<port>` or the public URL, no trailing slash.
    pub url: String,
    /// The listening port (the tunnel's remote port on the desktop).
    pub port: u16,
    /// True for a public URL: hooks post to it directly, no tunnel.
    pub public: bool,
    /// Install the SessionStart hook synchronously so its answer (the
    /// linked ticket's context) reaches Claude — the
    /// `work.session_start_context` setting (work graph M4.5), off by
    /// default. Set by the provisioning entry points from the store.
    pub session_start_context: bool,
    /// The loopback port this host's fleet-agent relays hooks on, when the
    /// host is an agent host whose agent reported one (`hello.hook_port`).
    /// Set per host by [`HubBase::for_host`]; with it, [`HubBase::hook_url`]
    /// is `http://127.0.0.1:<port>/hook` instead of the public URL's.
    pub hook_relay: Option<u16>,
}

impl HubBase {
    /// This base with the SessionStart context setting read from `store`
    /// (`work.session_start_context`).
    pub fn with_start_context(&self, store: &crate::store::Store) -> Self {
        Self {
            session_start_context: crate::service::settings::get_bool(
                store,
                crate::service::settings::WORK_SESSION_START_CONTEXT,
            ),
            ..self.clone()
        }
    }

    pub fn loopback(port: u16) -> Self {
        Self {
            url: format!("http://127.0.0.1:{port}"),
            port,
            public: false,
            session_start_context: false,
            hook_relay: None,
        }
    }

    /// A public base: `http(s)://host[:port]`, nothing after the authority
    /// (a single trailing `/` is tolerated and stripped). Lower-cased.
    ///
    /// The value is written into every host's hook block and MCP entry,
    /// printed by `fleet-hub init` and logged by `serve`, so anything beyond a
    /// bare authority is refused: userinfo (`user:pass@`), an empty host, a
    /// port that is not a u16, whitespace, a path, a query or a fragment.
    pub fn public(url: &str, port: u16) -> Result<Self, IpcError> {
        let lowered = url.trim().to_ascii_lowercase();
        let (scheme, rest) = if let Some(r) = lowered.strip_prefix("https://") {
            ("https", r)
        } else if let Some(r) = lowered.strip_prefix("http://") {
            ("http", r)
        } else {
            return Err(IpcError::new(
                codes::E_VALIDATE,
                "public URL must start with http:// or https://",
            ));
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        let invalid = |why: &str| {
            IpcError::new(
                codes::E_VALIDATE,
                format!("public URL must be scheme://host[:port] with nothing else: {why}"),
            )
        };
        if authority.chars().any(char::is_whitespace) {
            return Err(invalid("it contains whitespace"));
        }
        if authority.contains('@') {
            return Err(invalid("credentials (user@) are not allowed"));
        }
        if authority.contains(['/', '?', '#']) {
            return Err(invalid("no path, query or fragment"));
        }
        let parsed: axum::http::uri::Authority = authority
            .parse()
            .map_err(|e| invalid(&format!("'{authority}' is not a host[:port] ({e})")))?;
        if parsed.host().is_empty() {
            return Err(invalid("the host is empty"));
        }
        // The only acceptable text after the host is `:<digits fitting a u16>`;
        // do not rely on `Authority` for that (a bare `:` parses).
        let after_host = parsed
            .as_str()
            .strip_prefix(parsed.host())
            .unwrap_or(authority);
        let port_ok = match after_host.strip_prefix(':') {
            None => after_host.is_empty(),
            Some(p) => {
                !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
            }
        };
        if !port_ok {
            return Err(invalid("the port must be a number from 0 to 65535"));
        }
        Ok(Self {
            url: format!("{scheme}://{}", parsed.as_str()),
            port,
            public: true,
            session_start_context: false,
            hook_relay: None,
        })
    }

    /// From settings: `hub.public_url` when set, else loopback on `mcp.port`,
    /// whether or not the control API is enabled or serving there: a caller
    /// that writes it onto a host checks that itself (the desktop's
    /// `provision_hosts`, review w13-5). Refuses only a malformed public URL
    /// or port.
    pub fn read(s: &Store) -> Result<Self, IpcError> {
        let port = crate::mcp::settings::configured_port(s)?;
        match s
            .get_setting(SETTING_PUBLIC_URL)?
            .filter(|u| !u.trim().is_empty())
        {
            Some(url) => Self::public(&url, port),
            None => Ok(Self::loopback(port)),
        }
    }

    pub fn mcp_url(&self) -> String {
        format!("{}/mcp", self.url)
    }

    /// Where `host`'s Claude Code hooks should post: this base with
    /// [`HubBase::hook_relay`] set when the host is an agent host whose
    /// fleet-agent relays hooks on loopback (`Store::agent_hook_port`).
    ///
    /// Only a public hub uses the relay. Claude Code refuses an http hook
    /// whose host resolves to a private or link-local address, which a
    /// public name in front of an in-cluster ingress does; loopback it
    /// allows, so the agent carries the hook the last hop. A loopback hub
    /// (the desktop) already writes `127.0.0.1`, and an SSH host reaches it
    /// through its reverse tunnel, so neither changes.
    pub fn for_host(&self, store: &Store, host: &str) -> Self {
        let hook_relay = if self.public {
            store.agent_hook_port(host).ok().flatten()
        } else {
            None
        };
        Self {
            hook_relay,
            ..self.clone()
        }
    }

    /// The URL fleet's hooks post to: the agent's loopback relay when this
    /// base was made [`HubBase::for_host`] an agent host that has one, else
    /// this base's own `/hook`.
    pub fn hook_url(&self) -> String {
        match self.hook_relay {
            Some(port) if self.public => format!("http://127.0.0.1:{port}/hook"),
            _ => format!("{}/hook", self.url),
        }
    }

    /// The bearer the hooks carry, beside [`HubBase::hook_url`]: through an
    /// agent's loopback relay, the hook-only token derived from `token`
    /// (`mcp::auth::hook_token`, review w10-5), which a squatter on the relay
    /// port could use for `/hook` and nothing else; anywhere else, `token`.
    /// An older agent relays the bearer unchanged, so it needs no update.
    pub fn hook_token(&self, token: &str) -> String {
        match self.hook_relay {
            Some(_) if self.public => crate::mcp::auth::hook_token(token),
            _ => token.to_string(),
        }
    }

    /// The bearer the host's `arecord` stand-in presents on
    /// `/voice/capture`, from its own headers file: where the hooks carry a
    /// derived token, the voice-only one (`mcp::auth::voice_token`, review
    /// w01-3), so the hook bearer opens no microphone; anywhere else, `token`,
    /// which the host's files already hold.
    pub fn voice_token(&self, token: &str) -> String {
        match self.hook_relay {
            Some(_) if self.public => crate::mcp::auth::voice_token(token),
            _ => token.to_string(),
        }
    }

    /// The authority part (`host[:port]`), for the Host allowlist.
    ///
    /// Written as clients send it in `Host` (review w19-2): without a port
    /// that is its scheme's default (`https://hub:443` is `Host: hub` from a
    /// browser and from the desktop, and an allowlist entry with a port
    /// never matches a `Host` without one), and with a bracketed IPv6
    /// address in its canonical form.
    pub fn host(&self) -> String {
        let (default_port, authority) = match self.url.strip_prefix("https://") {
            Some(a) => (":443", a),
            None => (":80", self.url.trim_start_matches("http://")),
        };
        // An IPv6 literal's own colons are inside the brackets.
        let host_end = authority.rfind(']').map_or(0, |i| i + 1);
        let (host, port) = match authority[host_end..].rfind(':') {
            Some(i) => authority.split_at(host_end + i),
            None => (authority, ""),
        };
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .and_then(|h| h.parse::<std::net::Ipv6Addr>().ok())
            .map_or_else(|| host.to_string(), |ip| format!("[{ip}]"));
        let port = if port == default_port { "" } else { port };
        format!("{host}{port}")
    }
}

/// `hub.local_host`: whether this hub's own machine is a fleet host.
/// Unset -> true (the desktop); the daemon sets it false by default.
///
/// `false`, `0`, `no` and `off` all read as off, case- and
/// whitespace-insensitively; anything else — including a value nobody meant as
/// a boolean — keeps the default of on, so a typo never silently detaches a
/// desktop from its own machine. `fleet-hub` itself persists only the
/// canonical `"true"` / `"false"`; this is for a hand-edited or older state.db.
pub fn read_local_host(s: &Store) -> bool {
    match s.get_setting(SETTING_LOCAL_HOST).ok().flatten() {
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        None => true,
    }
}

/// Set once `hub.local_host` is off: every explicit `local` target is refused.
static LOCAL_HOST_DISABLED: AtomicBool = AtomicBool::new(false);

/// The refusal for a `local` target where there is no local host: a hub
/// started with `hub.local_host=false`, or a Windows desktop, which is a
/// client only (docs/windows.md) and says so rather than naming a hub.
pub const LOCAL_DISABLED_MESSAGE: &str = if cfg!(windows) {
    "host local does not exist on Windows: this desktop is a client for your \
     Linux and macOS hosts (see docs/windows.md)"
} else {
    "host local is disabled on this hub (hub.local_host=false)"
};

/// Turn the `local` host off for this process. Called once by `fleet-hub
/// serve` when `hub.local_host` is false, and by the Windows desktop at
/// startup.
/// Idempotent, and there is no way back: a process that disabled `local`
/// never runs anything on its own machine as a fleet host.
pub fn disable_local_host() {
    LOCAL_HOST_DISABLED.store(true, Ordering::SeqCst);
}

/// False only after [`disable_local_host`]; always true on the desktop.
pub fn local_host_enabled() -> bool {
    !LOCAL_HOST_DISABLED.load(Ordering::SeqCst)
}

/// Pure guard: `E_NOTFOUND` iff `alias` is `local` and the local host is off.
pub fn check_local_allowed(alias: &str, local_enabled: bool) -> Result<(), IpcError> {
    if alias == crate::service::projects::LOCAL_HOST && !local_enabled {
        return Err(IpcError::new(codes::E_NOTFOUND, LOCAL_DISABLED_MESSAGE));
    }
    Ok(())
}

/// [`check_local_allowed`] against this process's flag. Every entry point
/// that takes a host alias reaches it through `validate::host_alias`; every
/// branch that spawns on, or touches files of, the `local` host checks it
/// again before doing so.
pub fn ensure_local_allowed(alias: &str) -> Result<(), IpcError> {
    check_local_allowed(alias, local_host_enabled())
}

/// Put the `local` row of a process without a local host (a hub with
/// `hub.local_host=false`, a Windows desktop) out of sight, and ghost its
/// sessions. Returns how many sessions were retired. Idempotent.
///
/// The row is there because every `state.db` is seeded with one (and a hub's
/// may be a desktop's copy). Hidden, nothing lists it; marked unreachable,
/// nothing counts or polls it either (fleet_health, the account-usage tick);
/// reconcile skips it regardless. `update_host_probe` is the only
/// reachability setter, so the row's versions and last ping are written back
/// unchanged. Its sessions would stay live forever, since nothing probes
/// `local` here, and every click on one would hit the refusal: they are
/// ghosted instead (dismissable, reaped by the routine prune).
pub fn retire_local_host(s: &Store, now: i64) -> Result<usize, String> {
    let local_host = crate::service::projects::LOCAL_HOST;
    let hosts = s.list_hosts().map_err(|e| format!("list hosts: {e}"))?;
    if let Some(local) = hosts.iter().find(|h| h.alias == local_host) {
        if !local.hidden {
            // Remembered, so [`restore_local_host`] can tell fleet's hide
            // from a person's own (review w50-5).
            s.set_setting(SETTING_LOCAL_RETIRED, "1")
                .map_err(|e| format!("note the hidden local host: {e}"))?;
        }
        s.set_host_hidden(local_host, true)
            .map_err(|e| format!("hide the local host: {e}"))?;
        if local.reachable {
            s.update_host_probe(
                local_host,
                false,
                local.claude_version.as_deref(),
                local.tmux_version.as_deref(),
                local.last_pinged_at.unwrap_or(0),
            )
            .map_err(|e| format!("mark the local host unreachable: {e}"))?;
        }
    }
    retire_local_sessions(s, now)
        .map_err(|e| format!("retire the local host's sessions: {}", e.message))
}

/// Set (`1`) while the `local` row is hidden because [`retire_local_host`]
/// hid it, not a person. Fleet's own bookkeeping, not a setting anyone edits.
pub const SETTING_LOCAL_RETIRED: &str = "hub.local_retired";

/// What [`restore_local_host`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalRestore {
    /// The row is listed (or there is none): nothing to do.
    Visible,
    /// Fleet had hidden it and has now un-hidden it; the next reconcile
    /// pass probes it.
    Unhidden,
    /// It is hidden and fleet has no record of hiding it: a person's Hide,
    /// or a hub retired before the record existed. Left alone.
    StillHidden,
}

/// The other direction of [`retire_local_host`], for a process whose local
/// host is on again (review w50-5): a `local` row fleet hid comes back, so
/// Hosts lists it, New session offers it and reconcile probes it. A row a
/// person hid stays hidden. Idempotent.
pub fn restore_local_host(s: &Store) -> Result<LocalRestore, String> {
    let local_host = crate::service::projects::LOCAL_HOST;
    let retired = s
        .get_setting(SETTING_LOCAL_RETIRED)
        .map_err(|e| format!("read the hidden local host's note: {e}"))?
        .is_some();
    let hidden = s
        .get_host_row(local_host)
        .map_err(|e| format!("read the local host: {e}"))?
        .is_some_and(|h| h.hidden);
    if retired {
        if hidden {
            s.set_host_hidden(local_host, false)
                .map_err(|e| format!("unhide the local host: {e}"))?;
        }
        s.delete_setting(SETTING_LOCAL_RETIRED)
            .map_err(|e| format!("clear the hidden local host's note: {e}"))?;
    }
    Ok(match (hidden, retired) {
        (false, _) => LocalRestore::Visible,
        (true, true) => LocalRestore::Unhidden,
        (true, false) => LocalRestore::StillHidden,
    })
}

/// The `lost_reason` of a session a hub without a local host retired.
pub const LOST_LOCAL_DISABLED: &str = "local_disabled";

/// Self-heal for a hub with `hub.local_host=false`: ghost every live session
/// row on `local`. Such rows come with a `state.db` copied from a desktop;
/// reconcile never probes `local` here, so they would stay "live" forever
/// and every click on one would hit the refusal. Ghosting (not deleting)
/// keeps them dismissable and lets the routine prune reap them. Returns
/// how many rows were retired.
pub fn retire_local_sessions(s: &Store, now: i64) -> Result<usize, IpcError> {
    // Reap FIRST (task 5): every row still live is ghosted with its status
    // cleared, and every row an earlier start already ghosted is deleted —
    // nothing probes `local` here, so the routine prune never reaches them
    // (`docs/hub.md` said "pruned like any other ghost"; it was not). The
    // mark below then labels this start's ghosts `local_disabled`. Reaping
    // after the mark would delete them in the same start.
    let reaped = s.reap_host_ghosts(crate::service::projects::LOCAL_HOST, now)?;
    let lost = s.mark_host_sessions_lost(
        crate::service::projects::LOCAL_HOST,
        LOST_LOCAL_DISABLED,
        &[],
        now,
        0,
    )?;
    for row in lost.marked.iter().chain(&lost.reclassified) {
        if let Err(e) = s.insert_session_event(row.id, "lost", Some(LOST_LOCAL_DISABLED)) {
            tracing::warn!(
                session_id = row.id,
                error = %e.message,
                "[hub] retire local session: event not recorded"
            );
        }
    }
    Ok(lost.marked.len() + lost.reclassified.len() + reaped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn loopback_base_uses_the_port() {
        let b = HubBase::loopback(4180);
        assert_eq!(b.url, "http://127.0.0.1:4180");
        assert_eq!(b.mcp_url(), "http://127.0.0.1:4180/mcp");
        assert_eq!(b.hook_url(), "http://127.0.0.1:4180/hook");
        assert_eq!(b.host(), "127.0.0.1:4180");
        assert!(!b.public);
    }

    #[test]
    fn public_base_strips_trailing_slash_and_validates() {
        let b = HubBase::public("https://Fleet.Example.com/", 4180).unwrap();
        assert_eq!(b.url, "https://fleet.example.com");
        assert_eq!(b.hook_url(), "https://fleet.example.com/hook");
        assert_eq!(b.host(), "fleet.example.com");
        assert!(b.public);
        let with_port = HubBase::public("http://10.0.0.5:8443", 4180).unwrap();
        assert_eq!(with_port.host(), "10.0.0.5:8443");
        let named_port = HubBase::public("https://fleet.example.com:8443", 4180).unwrap();
        assert_eq!(named_port.url, "https://fleet.example.com:8443");
        assert_eq!(named_port.host(), "fleet.example.com:8443");
        let v6 = HubBase::public("http://[::1]:4180", 4180).unwrap();
        assert_eq!(v6.url, "http://[::1]:4180");
        assert_eq!(v6.host(), "[::1]:4180");
        for bad in [
            "ftp://x",
            "fleet.example.com",
            "https://x/mcp",
            "https://x?y=1",
            "https://x#frag",
            "https://x/?y=1",
            "https://x//",
            "",
            "https://",
            // userinfo would be written into every host's config and logged
            "https://user:pass@fleet.example.com",
            "https://@fleet.example.com",
            // port must be a u16
            "https://fleet.example.com:https",
            "https://fleet.example.com:99999",
            "https://fleet.example.com:",
            "https://fleet.example.com:+443",
            // no whitespace anywhere inside
            "https://fleet .example.com",
            "https://fleet.example.com\t:443",
            // empty host
            "https://:443",
        ] {
            let e = HubBase::public(bad, 4180).unwrap_err();
            assert_eq!(e.code, crate::ipc_error::codes::E_VALIDATE, "{bad}");
        }
    }

    #[test]
    fn read_prefers_the_public_url_setting() {
        let s = Store::open_in_memory().unwrap();
        s.set_setting(crate::mcp::SETTING_TOKEN, "tok").unwrap();
        s.set_setting(crate::mcp::SETTING_PORT, "4321").unwrap();
        assert_eq!(HubBase::read(&s).unwrap(), HubBase::loopback(4321));
        s.set_setting(SETTING_PUBLIC_URL, "https://fleet.example.com")
            .unwrap();
        let b = HubBase::read(&s).unwrap();
        assert_eq!(b.url, "https://fleet.example.com");
        assert_eq!(b.port, 4321);
        assert!(b.public);
    }

    #[test]
    fn read_refuses_without_a_master_token() {
        let s = Store::open_in_memory().unwrap();
        let e = HubBase::read(&s).unwrap_err();
        assert_eq!(e.code, crate::ipc_error::codes::E_PROVISION);
    }

    #[test]
    fn local_host_defaults_to_true_and_reads_false() {
        let s = Store::open_in_memory().unwrap();
        assert!(read_local_host(&s));
        s.set_setting(SETTING_LOCAL_HOST, "false").unwrap();
        assert!(!read_local_host(&s));
        s.set_setting(SETTING_LOCAL_HOST, "true").unwrap();
        assert!(read_local_host(&s));
    }

    /// `fleet-hub` persists canonical `"true"` / `"false"`, but a hand-edited
    /// state.db or an older writer can hold any of the usual spellings. Only
    /// an unambiguous "off" turns the local host off; everything else keeps
    /// the safe default of on.
    #[test]
    fn local_host_reads_every_falsey_spelling() {
        let s = Store::open_in_memory().unwrap();
        for off in [
            "false", "FALSE", "False", "0", "no", "NO", "off", "Off", " false ",
        ] {
            s.set_setting(SETTING_LOCAL_HOST, off).unwrap();
            assert!(!read_local_host(&s), "{off:?} must read as off");
        }
        for on in ["true", "TRUE", "1", "yes", "on", "", "banana"] {
            s.set_setting(SETTING_LOCAL_HOST, on).unwrap();
            assert!(read_local_host(&s), "{on:?} must read as on");
        }
    }

    #[test]
    fn check_local_allowed_refuses_only_local_when_disabled() {
        let e = check_local_allowed("local", false).unwrap_err();
        assert_eq!(e.code, crate::ipc_error::codes::E_NOTFOUND);
        assert_eq!(e.message, LOCAL_DISABLED_MESSAGE);
        #[cfg(unix)]
        assert_eq!(
            e.message,
            "host local is disabled on this hub (hub.local_host=false)"
        );
        assert!(check_local_allowed("local", true).is_ok());
        assert!(check_local_allowed("mefistos", false).is_ok());
        assert!(check_local_allowed("mefistos", true).is_ok());
    }

    #[test]
    fn local_host_is_enabled_unless_disabled() {
        // No unit test calls `disable_local_host` (it is process-wide; see
        // tests/local_host_guard.rs), so the default holds here.
        assert!(local_host_enabled());
        assert!(ensure_local_allowed("local").is_ok());
    }

    #[test]
    fn retire_local_sessions_ghosts_only_local_rows_once() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("local", None).unwrap();
        s.insert_host("devbox", Some("devbox")).unwrap();
        let on_local = s
            .upsert_session("a", "local", None, None, 1, 1, "running", None)
            .unwrap();
        let on_devbox = s
            .upsert_session("b", "devbox", None, None, 1, 1, "running", None)
            .unwrap();

        assert_eq!(retire_local_sessions(&s, 100).unwrap(), 1);
        let row = s.get_session_by_id(on_local).unwrap().unwrap();
        assert_eq!(row.status, "ghost");
        assert_eq!(row.lost_reason.as_deref(), Some(LOST_LOCAL_DISABLED));
        assert_eq!(row.lost_at, Some(100));
        let other = s.get_session_by_id(on_devbox).unwrap().unwrap();
        assert_ne!(other.status, "ghost", "a real host's rows are untouched");

        // The next start reaps what the first one ghosted (task 5): the
        // row is gone, not "dismissable forever".
        assert_eq!(retire_local_sessions(&s, 200).unwrap(), 1);
        assert!(s.get_session_by_id(on_local).unwrap().is_none());
        let other = s.get_session_by_id(on_devbox).unwrap().unwrap();
        assert_ne!(other.status, "ghost", "a real host's rows are untouched");
        // And a third finds nothing at all.
        assert_eq!(retire_local_sessions(&s, 300).unwrap(), 0);
    }

    /// data-sync F2: a `local` ghost kept saying `working` from the day it
    /// was copied; ghosting through the reap clears the live status.
    #[test]
    fn retire_local_sessions_clears_the_live_status_of_what_it_ghosts() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("local", None).unwrap();
        let id = s
            .upsert_session("a", "local", None, None, 1, 1, "running", None)
            .unwrap();
        s.conn_for_test()
            .execute(
                "UPDATE sessions SET claude_status='working', stuck_kind='oom' WHERE id=?1",
                [id],
            )
            .unwrap();
        retire_local_sessions(&s, 100).unwrap();
        let row = s.get_session_by_id(id).unwrap().unwrap();
        assert_eq!(row.status, "ghost");
        assert_eq!(row.claude_status, None);
        assert_eq!(row.stuck_kind, None);
    }
}
