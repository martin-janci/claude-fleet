//! The subcommands' bodies: opening the store, starting the same ticks and
//! server the desktop starts, and stopping them on a signal.

use crate::config::{resolve, resolve_data_dir, HubOptions, Resolved};
use crate::out;
use fleet_core::events::{BroadcastEventBus, EventBus, NoopEventBus};
use fleet_core::mcp::{
    self,
    settings::{ensure_master_token, ensure_personal_owner},
    McpGuards,
};
use fleet_core::service::hub::{
    SETTING_ALLOWED_HOSTS, SETTING_ALLOW_PLAINTEXT, SETTING_BIND, SETTING_LOCAL_HOST,
    SETTING_PUBLIC_URL, SETTING_TLS, SETTING_TLS_CERT, SETTING_TLS_KEY,
};
use fleet_core::service::operator::{OPERATOR_HOST, SETTING_OPERATOR_HOST};
use fleet_core::store::Store;
use std::collections::HashMap;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Open (creating when missing) `<data-dir>/state.db`. The data dir is the
/// only option resolved without the store: everything else reads its stored
/// `hub.*` values.
///
/// [`open_store_with_bus`] with the silent bus — every one-shot subcommand
/// (`init`, `token`, `ssh-key`, `healthcheck`, `pair`). Only `serve` has
/// subscribers to fan events out to.
pub(crate) fn open_store(
    opts: &HubOptions,
    env: &HashMap<String, String>,
) -> Result<Store, String> {
    open_store_with_bus(opts, env, Arc::new(NoopEventBus))
}

/// Open (creating when missing) `<data-dir>/state.db`, publishing row changes
/// to `bus`.
pub(crate) fn open_store_with_bus(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    bus: Arc<dyn EventBus>,
) -> Result<Store, String> {
    crate::config::refuse_blank_dir("--data-dir", opts.data_dir.as_ref(), "FLEET_HUB_DATA_DIR")?;
    let data_dir = resolve_data_dir(opts, env);
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| format!("create data dir {}: {e}", data_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Not fatal — the hub still runs on a dir it cannot chmod (a mounted
        // volume, a dir owned by someone else) — but never silent: the data
        // dir holds state.db and the master token. Printed through `out.rs`
        // rather than logged, because every subcommand opens the store and
        // only `serve` has logging up by this point; on `serve` the same line
        // reaches the journal as the process's stderr.
        if let Err(e) = std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700))
        {
            out::error(&format!(
                "could not restrict the data dir {} to 0700: {e}. \
                 It holds state.db and the master token — check its permissions.",
                data_dir.display()
            ));
        }
    }
    let db_path = data_dir.join("state.db");
    // Review w14-8: `docker compose pull && up -d` migrates on the first
    // open, and without a copy the only way back is yesterday's daily. Every
    // subcommand opens through here, so whichever runs first copies.
    use fleet_core::service::hub_storage::{backup_before_migrate, PreMigrate};
    // Review w03-4: a copy that cannot be taken stops the start, and under
    // `restart: unless-stopped` that is a loop. The operator who accepts a
    // migration without one says so here.
    let no_copy = std::env::var_os(NO_PRE_MIGRATE_COPY_ENV).is_some_and(|v| v == "1");
    match backup_before_migrate(&data_dir, fleet_core::store::now_unix()) {
        Ok(PreMigrate::NotNeeded) => {}
        Ok(PreMigrate::AlreadyTaken(path)) => out::error(&format!(
            "the copy taken before this migration is still current: {}",
            path.display()
        )),
        // stderr, not stdout: a `--json` subcommand's stdout stays its answer.
        Ok(PreMigrate::Taken(info)) => out::error(&format!(
            "copied the database to {} (schema {}) before migrating it",
            info.path.display(),
            info.schema.unwrap_or_default()
        )),
        Ok(PreMigrate::NoSpace(why)) => out::error(&format!(
            "migrating the database WITHOUT a copy first: {why}. \
             Free space and restart if you want one."
        )),
        Err(e) if no_copy => out::error(&format!(
            "migrating the database WITHOUT a copy first ({NO_PRE_MIGRATE_COPY_ENV}=1): \
             the copy failed: {e}"
        )),
        Err(e) => {
            return Err(format!(
                "not migrating the claude-fleet database at {}: the copy taken before a \
                 migration failed: {e}. Fix that (permissions of {}/backups?) and start again, \
                 go back to the previous image, or set {NO_PRE_MIGRATE_COPY_ENV}=1 to migrate \
                 without a copy.",
                db_path.display(),
                data_dir.display()
            ))
        }
    }
    let store = Store::open_with_bus(&db_path, bus).map_err(|e| {
        let advice = fleet_core::store::open_failure_advice(
            &e,
            // Review w14-2: a hub's database holds the master token, every
            // client pairing, people and the work graph; none of it is
            // re-discovered, and the dailies sit one folder away.
            "\nThe file is damaged. Do not delete it: it holds the master token, every \
             pairing and the work graph. Restore the newest backups/daily-*.db from the data \
             directory instead (docs/hub.md, Restore drill).",
        );
        format!(
            "failed to open the claude-fleet database at {}: {e}{advice}",
            db_path.display()
        )
    })?;
    fleet_core::service::provision::set_private_mode(&db_path);
    // Only now, with the store open and migrated (review w03-1): until then
    // every copy may be the one to go back to.
    fleet_core::service::hub_storage::prune_pre_migrate_copies(&data_dir);
    Ok(store)
}

/// Set to `1`, a pre-migration copy that fails does not stop the start.
const NO_PRE_MIGRATE_COPY_ENV: &str = "FLEET_HUB_NO_PRE_MIGRATE_COPY";

/// Resolve options against the settings in the opened store, so the checks
/// in `resolve` — the plaintext refusal above all — see the stored values.
fn resolve_with_store(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    bus: Arc<dyn EventBus>,
) -> Result<(Resolved, Arc<Mutex<Store>>), String> {
    let store = open_store_with_bus(opts, env, bus)?;
    let resolved = {
        let settings = |k: &str| store.get_setting(k).ok().flatten();
        resolve(opts, env, &settings)?
    };
    Ok((resolved, Arc::new(Mutex::new(store))))
}

/// Persist the resolved `hub.*` values (and force the API on) so MCP tools
/// that read settings — provisioning above all — see what the process runs with.
fn persist(store: &Mutex<Store>, r: &Resolved) -> Result<(), String> {
    let s = store
        .lock()
        .map_err(|_| "store lock poisoned".to_string())?;
    // `set_owned`, not a bare write (review w20-10): a flag that changes a
    // registered key leaves its row in the settings history.
    let set = |k: &str, v: &str| {
        fleet_core::service::settings::set_owned(
            &s,
            k,
            v,
            fleet_core::service::settings::Actor::System,
        )
        .map_err(|e| format!("write setting {k}: {e}"))
    };
    set(mcp::SETTING_ENABLED, "true")?;
    set(mcp::SETTING_PORT, &r.port.to_string())?;
    set(SETTING_BIND, &r.bind.to_string())?;
    set(SETTING_PUBLIC_URL, r.public_url.as_deref().unwrap_or(""))?;
    set(SETTING_ALLOWED_HOSTS, &r.allowed_hosts_explicit.join(","))?;
    set(
        SETTING_LOCAL_HOST,
        if r.local_host { "true" } else { "false" },
    )?;
    set(SETTING_OPERATOR_HOST, &r.operator_host)?;
    set(
        SETTING_ALLOW_PLAINTEXT,
        if r.allow_plaintext { "true" } else { "false" },
    )?;
    set(SETTING_TLS, r.tls.as_str())?;
    // "" for "none given", like every other optional value here: `resolve`
    // reads an empty setting as unset.
    let path = |p: &Option<std::path::PathBuf>| {
        p.as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    };
    set(SETTING_TLS_CERT, &path(&r.tls_cert))?;
    set(SETTING_TLS_KEY, &path(&r.tls_key))?;
    if !r.local_host {
        let now = fleet_core::store::now_unix();
        let retired = fleet_core::service::hub::retire_local_host(&s, now)?;
        if retired > 0 {
            tracing::info!(
                retired,
                "[hub] retired sessions left on the disabled local host"
            );
        }
    } else {
        use fleet_core::service::hub::LocalRestore;
        match fleet_core::service::hub::restore_local_host(&s)? {
            LocalRestore::Visible => {}
            LocalRestore::Unhidden => tracing::info!(
                "[hub] the local host is on again: its row, hidden while it was off, is listed"
            ),
            LocalRestore::StillHidden => tracing::warn!(
                "[hub] the local host is on but its row is hidden: Unhide `local` in Hosts to use it"
            ),
        }
    }
    Ok(())
}

/// Said on stderr whenever the master token is replaced: a running hub
/// keeps the token it started with (docs/hub.md), so the old one stays valid
/// until it restarts (review r04), and the CLI's calls, which read the new
/// one, are refused until then.
const REGENERATED_NOTE: &str = "note: a new master token is saved; a running hub still accepts \
     the old one until it restarts, and refuses the fleet-hub CLI's calls (401) until then. \
     Restart the hub now.";

pub fn init(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    regenerate: bool,
) -> Result<ExitCode, String> {
    let (r, store) = resolve_with_store(opts, env, Arc::new(NoopEventBus))?;
    persist(&store, &r)?;
    let token = {
        let s = store
            .lock()
            .map_err(|_| "store lock poisoned".to_string())?;
        if regenerate {
            s.set_setting(mcp::SETTING_TOKEN, &mcp::generate_token())
                .map_err(|e| e.to_string())?;
            // As `token regenerate` says it (review w11-8): every `hub_conn`
            // command reads the new token and gets 401 from a hub still
            // running on the old one.
            out::error(REGENERATED_NOTE);
        }
        // Multi-user M1: a hub knows whose it is before it serves anything.
        // Migration 098 inserts the personal owner, so this is normally one
        // index seek; it is called at every entry point that mints the
        // master token because a store opened outside `init` must have one
        // too, and no single entry point is guaranteed to run first.
        ensure_personal_owner(&s).map_err(|e| e.message)?;
        ensure_master_token(&s).map_err(|e| e.message)?
    };
    out::line(&format!("data dir: {}", r.data_dir.display()));
    out::line(&format!("listen:   {}:{}", r.bind, r.port));
    out::line(&format!(
        "public:   {}",
        r.public_url
            .as_deref()
            .unwrap_or("(none — loopback + reverse tunnels)")
    ));
    out::line("master token (shown once; `fleet-hub token show` prints it again):");
    out::line(&token);
    Ok(ExitCode::SUCCESS)
}

pub fn token(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    regenerate: bool,
) -> Result<ExitCode, String> {
    // Only the data dir matters here: `token` serves nothing, so the bind /
    // plaintext checks in `resolve` do not apply. It never creates a data dir
    // or a database: a token minted into a fresh one is not the hub's.
    let db = existing_db(&resolve_data_dir(opts, env))?;
    // `token show` against a hub that is RUNNING is the common case, and this
    // binary may be newer than the daemon's: read the stored token read-only
    // and unmigrated, so printing it cannot reshape the live database. Only
    // the two paths that must WRITE — `regenerate`, and minting the first
    // token into a database that has none — open it for real.
    if !regenerate {
        if let Some(token) = Store::open_read_only(&db)
            .ok()
            .and_then(|s| mcp::settings::McpSettings::read(&s).ok())
            .and_then(|cfg| cfg.token)
        {
            out::line(&token);
            return Ok(ExitCode::SUCCESS);
        }
    }
    let s = open_store(opts, env)?;
    if regenerate {
        s.set_setting(mcp::SETTING_TOKEN, &mcp::generate_token())
            .map_err(|e| e.to_string())?;
        out::error(REGENERATED_NOTE);
    }
    // The write paths of `token` are the other place a fresh database can
    // be minted into; give it its personal owner here too (see `init`).
    ensure_personal_owner(&s).map_err(|e| e.message)?;
    out::line(&ensure_master_token(&s).map_err(|e| e.message)?);
    Ok(ExitCode::SUCCESS)
}

/// `fleet-hub agent-token <host> [--rotate]`: print the token `fleet-agent
/// install` needs on that host. Only the token goes to stdout, so it can be
/// piped; everything else is a note on stderr.
pub fn agent_token(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    host: &str,
    rotate: bool,
) -> Result<ExitCode, String> {
    // Like `token`: never create a data dir or a database.
    existing_db(&resolve_data_dir(opts, env))?;
    let store = std::sync::Mutex::new(open_store(opts, env)?);
    let t = fleet_core::service::provision::agent_host_token(&store, host, rotate)
        .map_err(|e| e.message)?;
    if t.minted {
        out::error(&format!(
            "note: a new token for {host} is saved; an agent still connected on an older one \
             is cut off within a heartbeat. Install this one on {host}: \
             fleet-agent install --hub <url> --token-file -"
        ));
    }
    if t.mode != "full" {
        out::error(&format!(
            "warning: {host}'s token is {}, and /agent refuses it until its mode is full",
            t.mode
        ));
    }
    out::line(&t.token);
    Ok(ExitCode::SUCCESS)
}

/// `fleet-hub host-token-mode <host> <full|readonly>`: set a provisioned
/// host's control-API token mode, the headless counterpart of the desktop's
/// `set_host_token_mode`.
///
/// It exists because a `readonly` token is refused at `/agent` and **a
/// rotation keeps the mode**, so `agent-token --rotate` cannot undo it:
/// without this, a hub with no desktop beside it had no way back to a working
/// agent. Writes to the same database `agent-token` writes to, so the running
/// hub picks it up on its next check — within a heartbeat, or at once for the
/// next call routed to that host.
pub fn host_token_mode(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    host: &str,
    mode: &str,
) -> Result<ExitCode, String> {
    // Both arguments are checked before the database is opened, so a typo in
    // either one cannot be reported as a problem with the host's token.
    let mode = match mode {
        "full" | "readonly" => mode,
        other => {
            return Err(format!(
                "token mode must be 'full' or 'readonly', got '{other}'"
            ))
        }
    };
    // `host_alias_syntax`, not `host_alias`: the `local` guard the latter adds
    // is about running commands on the hub's own machine, which setting a
    // stored mode does not do.
    fleet_core::validate::host_alias_syntax(host).map_err(|e| e.message)?;
    // Like `token` and `agent-token`: never create a data dir or a database.
    // A mode set in a fresh one would belong to no hub.
    existing_db(&resolve_data_dir(opts, env))?;
    let store = open_store(opts, env)?;
    store
        .set_host_token_mode(host, mode)
        .map_err(|e| e.message)?;
    // Only for the note below; a host row that has gone missing under a token
    // that has not is not this command's problem to report.
    let agent_host = store
        .get_host_row(host)
        .ok()
        .flatten()
        .is_some_and(|h| h.transport == "agent");
    if agent_host {
        out::error(&match mode {
            "readonly" => format!(
                "note: {host} is an agent host, and /agent refuses a readonly token — \
                 any agent connected now is cut off within a heartbeat"
            ),
            _ => format!(
                "note: an agent on {host} that was being refused reconnects by itself \
                 within about a minute; restarting it only hurries that along"
            ),
        });
    }
    out::line(&format!("{host}: token mode is now {mode}"));
    Ok(ExitCode::SUCCESS)
}

/// `<data-dir>/state.db` when it exists; `token` must never create one.
pub(crate) fn existing_db(data_dir: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let db = data_dir.join("state.db");
    if db.is_file() {
        Ok(db)
    } else {
        Err(format!(
            "no hub database at {}; run fleet-hub init first (or pass --data-dir)",
            db.display()
        ))
    }
}

/// What `ssh-key` does, from which halves of `~/.ssh/id_ed25519` exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    /// Both halves are there: print the public key.
    Print,
    /// The public key is there but its private half is NOT: print it, and say
    /// so. The operator is about to install it in a host's `authorized_keys`,
    /// where it would authorize a key this hub can no longer prove it holds.
    PrintOrphaned,
    /// Only the private key: derive the public half from it.
    Derive,
    /// Neither: generate a new key pair.
    Generate,
}

impl KeyAction {
    /// True when the public key is already on disk and only gets printed.
    #[cfg(test)]
    fn prints(self) -> bool {
        matches!(self, KeyAction::Print | KeyAction::PrintOrphaned)
    }
}

fn key_action(private_exists: bool, public_exists: bool) -> KeyAction {
    match (private_exists, public_exists) {
        (true, true) => KeyAction::Print,
        (false, true) => KeyAction::PrintOrphaned,
        (true, false) => KeyAction::Derive,
        (false, false) => KeyAction::Generate,
    }
}

/// The whole `healthcheck` budget: connect, write and read together. Docker's
/// `HEALTHCHECK --timeout=5s` kills the probe at 5 s, so one deadline for the
/// whole sequence — not three that each restart — is what keeps the worst case
/// under it.
const HEALTHCHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// The body `fleet-core`'s unauthenticated `/healthz` route answers with. A
/// literal, not an import: `fleet-core` keeps it private, and the string is
/// the wire contract between the two crates.
const HEALTHZ_MARKER: &str = "fleet-hub ok";

/// Send one unauthenticated `GET /healthz` to `addr` and return the response's
/// status line — but only when the answer is really a fleet hub: an HTTP/1.x
/// status line AND [`HEALTHZ_MARKER`] in the body. Any other listener that
/// happens to hold the port (a proxy, a dev server) answers HTTP too, and used
/// to read as healthy.
///
/// `timeout` is ONE budget for the whole exchange. Per-operation timeouts
/// restarted on every read, so a peer that dripped a byte at a time — or
/// stalled after each of connect, write and read — could hold the probe open
/// for multiples of the budget and outlive Docker's own `--timeout`.
///
/// `tls` must match how the hub serves: a hub terminating TLS answers a
/// plaintext probe with an alert or a dropped connection, and a plaintext hub
/// cannot complete a handshake. The whole budget covers the handshake too.
async fn probe(
    addr: std::net::SocketAddr,
    timeout: std::time::Duration,
    tls: bool,
) -> Result<String, String> {
    match tokio::time::timeout(timeout, probe_exchange(addr, tls)).await {
        Ok(r) => r,
        Err(_) => Err(format!(
            "{addr} did not answer within {:.0?}",
            timeout.as_secs_f32()
        )),
    }
}

/// Connect (handshaking when `tls`), then run the exchange; [`probe`] puts the
/// deadline on the whole thing.
async fn probe_exchange(addr: std::net::SocketAddr, tls: bool) -> Result<String, String> {
    let tcp = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let conn = maybe_tls(tcp, addr, tls).await?;
    exchange(conn, addr).await
}

/// Either a plain TCP connection or the client half of a TLS handshake over
/// one, behind one `AsyncRead + AsyncWrite` front — so a caller that already
/// has its own `TcpStream` (this probe's [`exchange`], and `pair::exchange`)
/// can read and write it without knowing which transport [`maybe_tls`]
/// picked.
pub(crate) enum Conn {
    Plain(tokio::net::TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>),
}

impl tokio::io::AsyncRead for Conn {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Conn::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for Conn {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Conn::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Conn::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            Conn::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Conn::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Wrap an already-connected `tcp` in a TLS client handshake when `tls`,
/// using the probe's no-verification trust story (see
/// [`crate::tls::insecure_probe_client`]): every caller of this dials
/// `127.0.0.1` only, and the hub's certificate is issued for its public
/// domain, which `127.0.0.1` can never match. `pair::exchange` reuses this
/// rather than carrying a second TLS client.
pub(crate) async fn maybe_tls(
    tcp: tokio::net::TcpStream,
    addr: std::net::SocketAddr,
    tls: bool,
) -> Result<Conn, String> {
    if !tls {
        return Ok(Conn::Plain(tcp));
    }
    // The server's certificate is issued for its public domain, so it can
    // never match `127.0.0.1`; `insecure_probe_client` is why that is fine
    // for a liveness probe. The name below is only what goes in SNI.
    let name = rustls_pki_types::ServerName::IpAddress(addr.ip().into());
    let conn = crate::tls::insecure_probe_client()
        .connect(name, tcp)
        .await
        .map_err(|e| format!("TLS handshake with {addr}: {e}"))?;
    Ok(Conn::Tls(Box::new(conn)))
}

/// Write `request` to `conn` and read the whole response back, capped at
/// `cap` bytes — the one write-then-read-to-end both this probe and
/// [`crate::pair`]'s `exchange` need, over whatever transport [`maybe_tls`]
/// produced.
///
/// `tolerate_partial` is what each caller does when the read itself fails
/// AFTER some bytes already arrived (a peer that answers and then resets —
/// e.g. because it never read this connection's own request out of its
/// receive buffer before closing — has still answered, in one caller's eyes
/// but not the other's):
/// - `true` (this probe, [`exchange`] below): keep the bytes, exactly as
///   [`exchange`]'s liveness check has always tolerated — proven by
///   `healthcheck_fails_on_a_closed_port_or_a_non_http_answer`, whose fixture
///   never drains the client's request and so gets reset after answering.
/// - `false` ([`crate::pair::exchange`]): propagate the read error, same as
///   before this write-then-read was shared — `pair`/`client` want the plain
///   network error, not a downstream JSON-RPC parse failure over truncated
///   bytes.
///
/// An error with NOTHING read yet is always a real failure, in both modes.
///
/// The request text, the cap, and what each caller does with the bytes
/// afterward (validate a liveness body here; parse an HTTP response there)
/// also differ and stay with each caller — only this shape is identical
/// between them.
pub(crate) async fn write_and_read(
    mut conn: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    addr: std::net::SocketAddr,
    request: &str,
    cap: u64,
    tolerate_partial: bool,
) -> Result<Vec<u8>, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    conn.write_all(request.as_bytes())
        .await
        .map_err(|e| format!("send to {addr}: {e}"))?;
    // TLS needs an explicit flush: the record is buffered until one.
    conn.flush()
        .await
        .map_err(|e| format!("send to {addr}: {e}"))?;
    let mut raw = Vec::new();
    let read = conn.take(cap).read_to_end(&mut raw).await;
    if !tolerate_partial || raw.is_empty() {
        read.map_err(|e| format!("read from {addr}: {e}"))?;
    }
    Ok(raw)
}

/// The write-read half, over whatever transport [`probe_exchange`] opened,
/// plus the liveness validation only this probe needs.
async fn exchange<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    conn: S,
    addr: std::net::SocketAddr,
) -> Result<String, String> {
    // Status line plus the short body is all we need; bound what a stray peer
    // can make us read.
    let req = format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    let raw = write_and_read(conn, addr, &req, 1024, true).await?;
    if raw.is_empty() {
        return Err(format!("{addr} closed without answering"));
    }
    let text = String::from_utf8_lossy(&raw);
    let status = text
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_string();
    if !status.starts_with("HTTP/1.") {
        return Err(format!("{addr} did not answer HTTP: {status:?}"));
    }
    if !text.contains(HEALTHZ_MARKER) {
        return Err(format!(
            "{addr} answered {status} but not a fleet-hub liveness body: \
             something else is listening on this port"
        ));
    }
    Ok(status)
}

/// `fleet-hub healthcheck`: probe the local listener without opening the
/// store (it runs next to a live `serve`).
///
/// Port: flag > `FLEET_HUB_PORT` > default; the stored `mcp.port` is
/// deliberately not read. **TLS is resolved the same way** — flag >
/// `FLEET_HUB_TLS` > `off` — and the stored `hub.tls` likewise is not read,
/// because reading it would mean opening `state.db` from a second process
/// while `serve` holds it, which is exactly what this subcommand promises not
/// to do. That costs nothing in the setup this exists for: the Dockerfile's
/// `CMD ["fleet-hub", "healthcheck"]` inherits the container's environment,
/// so `FLEET_HUB_TLS=cert` reaches the probe as it reaches `serve`. A hub
/// configured only by stored settings needs `--tls` (or the env) on the probe.
pub async fn healthcheck(
    port: Option<u16>,
    tls: Option<String>,
    env: &HashMap<String, String>,
) -> Result<ExitCode, String> {
    let status = healthcheck_probe(port, tls, env).await?;
    out::line(&format!("healthy: {status}"));
    Ok(ExitCode::SUCCESS)
}

/// The `/healthz` probe `healthcheck` and `healthcheck --ready` share.
async fn healthcheck_probe(
    port: Option<u16>,
    tls: Option<String>,
    env: &HashMap<String, String>,
) -> Result<String, String> {
    // A blank env value is unset, as `serve` reads it (`config::pick`):
    // parsing it raw made every probe of a serving hub fail (review w33-3).
    let set = |k: &str| env.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
    let port = match (port, set("FLEET_HUB_PORT")) {
        (Some(p), _) => p,
        (None, Some(v)) => {
            crate::config::parse_port(v).map_err(|e| format!("FLEET_HUB_PORT {e}"))?
        }
        (None, None) => mcp::DEFAULT_PORT,
    };
    let mode = match (tls, set("FLEET_HUB_TLS")) {
        (Some(v), _) => crate::config::TlsMode::parse(v.trim())?,
        (None, Some(v)) => crate::config::TlsMode::parse(v)?,
        (None, None) => crate::config::TlsMode::default(),
    };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    probe(addr, HEALTHCHECK_TIMEOUT, mode.terminates_tls())
        .await
        .map_err(|e| format!("unhealthy: {e}"))
}

/// `healthcheck --ready`: the `/healthz` probe, plus the readiness file the
/// running `serve` keeps (see `ready.rs`). Exit 0 only when live, fresh and
/// ready. With `json`, the verdict is printed whatever it is, so
/// `fleet-updater` reads the build identity from the same call.
pub async fn healthcheck_ready(
    port: Option<u16>,
    tls: Option<String>,
    data_dir: Option<std::path::PathBuf>,
    json: bool,
    env: &HashMap<String, String>,
) -> Result<ExitCode, String> {
    let live = healthcheck_probe(port, tls, env).await.map(|_| ());
    let data_dir = data_dir
        .filter(|p| p.to_str().is_none_or(|s| !s.trim().is_empty()))
        .or_else(|| crate::config::env_path(env, "FLEET_HUB_DATA_DIR"))
        .unwrap_or_else(crate::config::default_data_dir);
    let report = crate::ready::judge(
        live,
        crate::ready::read(&data_dir),
        fleet_core::store::now_unix(),
        crate::ready::pid_alive,
    );
    if json {
        out::line(&serde_json::to_string(&report).map_err(|e| e.to_string())?);
    } else if report.ready {
        let h = report.hub.as_ref().expect("ready implies a readiness file");
        out::line(&format!(
            "ready: fleet-hub {} (commit {}, build {}, schema {})",
            h.version,
            h.commit,
            h.build_id,
            h.schema
                .map(|s| s.to_string())
                .unwrap_or_else(|| "none".into())
        ));
    } else {
        out::error(&format!(
            "not ready: {}",
            report.error.as_deref().unwrap_or("unknown")
        ));
    }
    Ok(if report.ready {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `backup`: an online copy of `state.db` (`fleet_core::store::backup`).
pub fn backup(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    to: Option<std::path::PathBuf>,
    prefix: &str,
    json: bool,
) -> Result<ExitCode, String> {
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("--prefix must be [A-Za-z0-9._-]+, got '{prefix}'"));
    }
    let data_dir = resolve_data_dir(opts, env);
    let db = existing_db(&data_dir)?;
    let dest = match to {
        // A directory names where the backup goes, not the file (w76-8):
        // the default name, with `--prefix`, inside it.
        Some(p) if p.is_dir() => default_backup_path(&p, prefix, fleet_core::store::now_unix()),
        Some(p) => p,
        None => {
            let dir = data_dir.join("backups");
            fleet_core::store::backup::create_private_dir(&dir)?;
            default_backup_path(&dir, prefix, fleet_core::store::now_unix())
        }
    };
    let info = fleet_core::store::backup::backup_to(&db, &dest)?;
    if json {
        out::line(&serde_json::to_string(&info).map_err(|e| e.to_string())?);
    } else {
        out::line(&format!(
            "backup: ok {} ({} bytes, schema {})",
            info.path.display(),
            info.bytes,
            info.schema
                .map(|s| s.to_string())
                .unwrap_or_else(|| "none".into())
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// `<dir>/<prefix>-YYYYmmdd-HHMMSS.db` in UTC, as `deploy/hub/backup.sh`
/// names them, with `-<n>` when two land in the same second.
fn default_backup_path(dir: &std::path::Path, prefix: &str, now: i64) -> std::path::PathBuf {
    let stamp = utc_stamp(now);
    let first = dir.join(format!("{prefix}-{stamp}.db"));
    if !first.exists() {
        return first;
    }
    (1..)
        .map(|n| dir.join(format!("{prefix}-{stamp}-{n}.db")))
        .find(|p| !p.exists())
        .expect("an unbounded range always finds a free name")
}

/// `YYYYmmdd-HHMMSS` for a unix time: the RFC 3339 stamp fleet-update
/// already formats, without its separators.
fn utc_stamp(t: i64) -> String {
    let rfc = fleet_update::time::format_rfc3339(t);
    let (date, time) = rfc
        .split_once('T')
        .expect("format_rfc3339 always writes a 'T'");
    format!(
        "{}-{}",
        date.replace('-', ""),
        time.trim_end_matches('Z').replace(':', "")
    )
}

pub fn ssh_key() -> Result<ExitCode, String> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or("HOME is not set")?;
    let ssh_dir = home.join(".ssh");
    let key = ssh_dir.join("id_ed25519");
    let pubkey = key.with_extension("pub");
    // `symlink_metadata`: even a dangling symlink counts as an existing
    // private key, so it is never handed to `ssh-keygen` to overwrite.
    let private_exists = std::fs::symlink_metadata(&key).is_ok();
    match key_action(private_exists, pubkey.exists()) {
        KeyAction::Print => {}
        KeyAction::PrintOrphaned => {
            // Both channels: the log, for a hub whose `serve` has logging up,
            // and one line on STDERR so an operator running `fleet-hub ssh-key`
            // interactively sees it. STDERR, not stdout, keeps
            // `fleet-hub ssh-key | ssh host 'cat >> authorized_keys'` exact.
            tracing::warn!(
                private_key = %key.display(),
                "the private key is missing; the public key below cannot authenticate until it is restored"
            );
            out::error(&format!(
                "warning: the private key {} is missing. The public key below is printed as found, \
                 but this hub cannot authenticate with it until the private key is restored.",
                key.display()
            ));
        }
        KeyAction::Derive => {
            let o = fleet_core::proc::std_command("ssh-keygen")
                .arg("-y")
                .arg("-f")
                .arg(&key)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("run ssh-keygen: {e}"))?;
            if !o.status.success() {
                return Err(format!(
                    "ssh-keygen -y -f {} exited with {}: {}",
                    key.display(),
                    o.status,
                    String::from_utf8_lossy(&o.stderr).trim()
                ));
            }
            write_public_key(&pubkey, &o.stdout)?;
        }
        KeyAction::Generate => {
            std::fs::create_dir_all(&ssh_dir).map_err(|e| format!("create ~/.ssh: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700));
            }
            let st = fleet_core::proc::std_command("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "fleet-hub", "-f"])
                .arg(&key)
                .status()
                .map_err(|e| format!("run ssh-keygen: {e}"))?;
            if !st.success() {
                return Err(format!("ssh-keygen exited with {st}"));
            }
        }
    }
    let text =
        std::fs::read_to_string(&pubkey).map_err(|e| format!("read {}: {e}", pubkey.display()))?;
    out::line(text.trim_end());
    Ok(ExitCode::SUCCESS)
}

/// Write a derived public key as `0644`, refusing to replace a file that
/// appeared in the meantime.
fn write_public_key(path: &std::path::Path, text: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o644);
    }
    let mut f = o
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(text)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        // The umask (0077 under the systemd unit) narrowed the create mode.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    }
    Ok(())
}

/// The file whose advisory lock says "a `serve` runs on this data dir".
const SERVE_LOCK_FILE: &str = "run/serve.lock";

/// Take the data dir's serve lock, or say who has it.
///
/// Nothing else stopped a second `serve` on one data dir (review w33-1):
/// under Docker `docker compose run --rm fleet-hub` has its own network
/// namespace, so even the bind succeeds and two hubs tick on one
/// `state.db`; on a bare box the bind fails, but only after the start-up
/// sweeps had failed the live hub's downloads and agent installs. An
/// advisory lock (`flock`) holds across containers that share the volume
/// and is released by the kernel when the process ends, however it ends.
///
/// A filesystem that cannot lock at all is not a reason to refuse to
/// start: that is logged and the hub runs without the guard.
fn take_serve_lock(data_dir: &std::path::Path) -> Result<std::fs::File, String> {
    let path = data_dir.join(SERVE_LOCK_FILE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(format!(
                "another fleet-hub serve is using {}; stop it first (one-off commands \
                 name their subcommand: `fleet-hub token show`, not a second `serve`)",
                data_dir.display()
            ));
        }
        Err(std::fs::TryLockError::Error(e)) => out::error(&format!(
            "could not lock {} ({e}); starting without the one-serve-per-data-dir guard",
            path.display()
        )),
    }
    Ok(file)
}

pub async fn serve(opts: &HubOptions, env: &HashMap<String, String>) -> Result<ExitCode, String> {
    // The e2e fake-tracker override (work graph M10.2), checked before
    // anything starts: a hub built without the test-only `e2e` feature, or
    // any release build, refuses to start with it set rather than ignore it.
    let tracker_override = env
        .get(fleet_core::service::trackers::E2E_TRACKER_PORT_ENV)
        .cloned();
    fleet_core::service::trackers::e2e_loopback_port(tracker_override.as_deref())?;
    // The one store in the process that publishes: `serve` is where a paired
    // client can be listening on `GET /events`. Every other subcommand is a
    // one-shot with no subscribers and keeps the silent bus.
    let bus = Arc::new(BroadcastEventBus::default());
    // Before the store is opened: a second `serve` on this data dir must
    // touch nothing (review w33-1). Held until the process exits.
    crate::config::refuse_blank_dir("--data-dir", opts.data_dir.as_ref(), "FLEET_HUB_DATA_DIR")?;
    let _serve_lock = take_serve_lock(&resolve_data_dir(opts, env))?;
    let (r, store) = resolve_with_store(opts, env, Arc::clone(&bus) as Arc<dyn EventBus>)?;
    match fleet_core::logging::init_in_with(&r.log_dir, true) {
        Ok(dir) => tracing::info!(log_dir = %dir.display(), "file logging on"),
        Err(e) => {
            fleet_core::logging::init_stderr_fallback();
            tracing::warn!(error = %e, "file logging unavailable; logging to stderr only");
        }
    }
    fleet_core::logging::install_panic_hook();
    if let Some(warning) = crate::config::plaintext_exposure_warning(&r) {
        tracing::warn!("{warning}");
    }
    persist(&store, &r)?;
    // This fleet's identity, minted now rather than on its first federation
    // message: the `/events` ready frame reports it (read-only, never minting)
    // so a desktop showing several hubs can tell one hub behind two URLs
    // apart from two hubs (multi-hub design D8).
    if let Err(e) = fleet_core::service::address::ensure_local_fleet_id(&store) {
        tracing::warn!(error = %e.message, "fleet id: could not mint one");
    }
    // File downloads live under the data dir; a copy the last run left
    // half-done fails now, before a client can ask for it.
    if let Ok(s) = store.lock() {
        // A queued prompt the last run was typing when it stopped is failed
        // and listed, not left recorded as sent (review w35-1).
        match s.fail_interrupted_deferred_prompts(fleet_core::store::now_unix()) {
            Ok(0) => {}
            Ok(n) => tracing::warn!(n, "queued prompts cut off mid-typing by the last stop"),
            Err(e) => tracing::warn!(error = %e, "could not fail interrupted queued prompts"),
        }
        match fleet_core::service::downloads::init(&r.data_dir, &s) {
            Ok(dir) => tracing::info!(dir = %dir.display(), "downloads ready"),
            Err(e) => tracing::warn!(error = %e, "downloads unavailable"),
        }
        // The hub's own disk and backups in `fleet_health.storage`.
        fleet_core::service::hub_storage::init(&r.data_dir);
        // The release-file mirror (`update.mirror`, update design S9).
        if let Err(e) = fleet_core::service::update::mirror::init(&r.data_dir) {
            tracing::warn!(error = %e, "update mirror unavailable");
        }
        // Likewise an agent install the last run left `running`: its job
        // died with that process, and it would refuse a new one for 30 min.
        if let Err(e) = fleet_core::service::agent_install::fail_interrupted(&s) {
            tracing::warn!(error = %e.message, "agent installs: could not fail interrupted jobs");
        }
    }
    // `/events` stamps `needs_attention` without a store, so it is handed
    // the `context_full` threshold `list_sessions` reads; later writes
    // (`set_setting`, `fleet-hub decide` and the desktop all go through the
    // running hub) reach it through `service::settings::set`.
    if let Ok(s) = store.lock() {
        bus.set_context_red_pct(fleet_core::service::health::context_red_pct(&s));
        // …and the host rows the three `Blocked` reasons start from; the bus
        // follows every later probe itself (step 2.6).
        match s.list_hosts() {
            Ok(hosts) => bus.attention_seeded(&hosts, &[]),
            Err(e) => tracing::warn!("attention facts: list_hosts failed: {e}"),
        }
    }
    if !r.local_host {
        // Before the control API and the ticks start: from here on every
        // tool or command naming host `local` is refused with E_NOTFOUND
        // instead of running on this machine.
        fleet_core::service::hub::disable_local_host();
        if r.operator_host == OPERATOR_HOST {
            // Not an error: the fleet works without the agent panel. But the
            // panel will say "nowhere to start it" until this is set, and
            // the log is where the operator looks first.
            tracing::warn!(
                "the UX agent's operator is homed on `local`, which this hub does not have \
                 (local_host=false); the agent panel is unavailable until \
                 --operator-host / FLEET_HUB_OPERATOR_HOST names a fleet host"
            );
        }
    }
    let token = {
        let s = store
            .lock()
            .map_err(|_| "store lock poisoned".to_string())?;
        // Before the listener: every `Caller` this process resolves asks who
        // the personal owner is, and a hub that cannot answer fails closed
        // (see `ensure_personal_owner`). Serving without one would refuse
        // every session read, which is safe but useless.
        ensure_personal_owner(&s).map_err(|e| e.message)?;
        ensure_master_token(&s).map_err(|e| e.message)?
    };
    let base = r.base()?;

    // Routed, not SSH-only: a host row whose `transport` is `'agent'` is
    // reached through the `fleet-agent` connected for it, every other host
    // over SSH exactly as before. The registry comes back out of
    // `ssh.agent_registry()` for the `/agent` endpoint to register on. The
    // desktop builds `SshClient::new()` instead and routes nothing.
    let ssh = Arc::new(fleet_core::ssh::SshClient::with_agents(
        fleet_core::agent::AgentRegistry::new(),
        Arc::clone(&store),
    ));
    let reg = fleet_core::cancel::CancellationRegistry::new();
    let tunnels = Arc::new(fleet_core::service::tunnel::TunnelSupervisor::new());
    // A call that waits for a person parks its nonce here and tells the
    // owner's devices the queue moved (`confirm:changed`, ids-free); the
    // owner's paired desktop or phone lists and answers it through
    // `mcp_confirms` / `answer_mcp_confirm` (redesign step 9.2). Unanswered,
    // it expires with CONFIRM_TTL like on a desktop.
    let confirm_bus = Arc::clone(&bus);
    // Single sign-on (Keycloak / OIDC): read from the environment only — the
    // client secret must not sit in `state.db` beside what it guards. A
    // half-configured provider fails the start rather than leaving sign-in
    // silently off.
    let oidc =
        fleet_core::mcp::oidc::OidcConfig::from_lookup(|k| env.get(k).cloned())?.map(|cfg| {
            tracing::info!(
                issuer = %cfg.issuer,
                client_id = %cfg.client_id,
                auto_provision = cfg.auto_provision,
                roles = ?cfg.allowed_roles,
                "single sign-on on: devices pair through {}/auth/oidc/start",
                base.url.trim_end_matches('/')
            );
            Arc::new(fleet_core::mcp::oidc::OidcProvider::new(cfg))
        });
    let guards = McpGuards::new(Arc::new(
        move |req: &fleet_core::mcp::guard::ConfirmRequest| {
            tracing::info!(
                tool = %req.tool,
                caller = %req.caller,
                "confirmation requested; waiting for the owner's device"
            );
            confirm_bus.confirm_changed();
        },
    ))
    .with_oidc(oidc);

    warn_if_confirm_destructive(&store);

    // Before the listener exists: a hub told to serve TLS that cannot build an
    // acceptor must exit 1 with the reason, never fall back to plaintext on
    // the port a client expects to be encrypted.
    let tls = crate::tls::acceptor(&r)?;
    let addr = std::net::SocketAddr::from((r.bind, r.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("could not bind {addr}: {e}"))?;
    spawn_loopback_forward(r.bind, r.port).await;

    // Task 5: close every unresolved `session_move_waiting` as
    // `hub_restarted` before the listener below can serve a single request —
    // a waiter lives only in this process's memory, so a wait this restarted
    // process cannot possibly still be honouring must not linger for a
    // reopened desktop to show. Must run before `mcp::start_with_listener`,
    // not merely before `serve` returns: that call hands the bound
    // `listener` to the axum server and awaits only its setup, not a client
    // — a request can be served the instant it returns. Logged, never fatal:
    // a store this broken already fails `persist`/`ensure_master_token`
    // above.
    match fleet_core::service::move_session::wait::sweep_unresolved_waits(&store) {
        Ok(0) => {}
        Ok(n) => tracing::info!("closed {n} stale move-wait(s) as hub_restarted at startup"),
        Err(e) => tracing::warn!("sweep_unresolved_waits at startup failed: {e}"),
    }
    // w17-2: a run whose start prompt the previous process was still
    // waiting to type is failed (the mission retries it) rather than left
    // holding its slot with an idle worker; nothing here waits for it now.
    match fleet_core::service::work::resume::sweep_undelivered_run_prompts(&store, &ssh) {
        0 => {}
        n => tracing::info!("failed {n} run(s) whose prompt a restart left untyped"),
    }

    // Readers off the writer: read-only connections on the same file for the
    // token cache in `authorize` and the plain read tools. Opened here, after
    // `resolve_with_store` has migrated the file and switched it to WAL;
    // `None` (a filesystem that refused WAL, a file that would not open
    // read-only) leaves every read on the writer, as before.
    let read_pool = match fleet_core::store::ReadPool::open(
        &r.data_dir.join("state.db"),
        fleet_core::store::READ_POOL_SIZE,
    ) {
        // The facts `needs_attention` is decided from live on the bus, not
        // in the file: a pooled read must see the writer's.
        Ok(Some(pool)) => Some(Arc::new(
            pool.following(Arc::clone(&bus) as Arc<dyn EventBus>),
        )),
        Ok(None) => {
            tracing::warn!("state.db is not in WAL; every read stays on the writer");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not open the read pool; every read stays on the writer");
            None
        }
    };
    // A request that expires announces nothing by itself: without this, its
    // card on the phone and the desktop stayed up (answering it only said
    // "expired") until something else moved the queue.
    tokio::spawn(announce_expired_confirms(
        Arc::clone(&guards.confirms),
        Arc::clone(&bus),
        CONFIRM_EXPIRY_CHECK,
    ));
    // Kept for the stop path: the cards still waiting then (review w49-3).
    let confirms_at_stop = Arc::clone(&guards.confirms);
    let (shutdown, serve_task) = mcp::start_with_listener(
        Arc::clone(&store),
        Arc::clone(&ssh),
        Arc::clone(&reg),
        Arc::clone(&tunnels),
        guards,
        listener,
        token,
        r.allowed_hosts.clone(),
        // One fresh subscription per `GET /events` connection, plus the
        // replay history a reconnecting client resumes from.
        Some(Arc::clone(&bus).into()),
        read_pool,
        tls,
    )
    .await?;
    if let Err(e) = fleet_core::service::provision::reestablish_tunnels(&store, &tunnels, &base) {
        tracing::warn!(error = %e.message, "re-establishing host tunnels failed");
    }
    // hosts F1: every host ran skills from 15 hub upgrades ago. A minute
    // after start (the first reconcile pass has refreshed `reachable`),
    // refresh the content of every host whose fingerprint is not this
    // build's — no token, no `~/.claude.json`, nothing a person must watch.
    let reprovision = fleet_core::service::provision::spawn_reprovision_stale(
        Arc::clone(&store),
        Arc::clone(&ssh),
        base.clone(),
        std::time::Duration::from_secs(60),
    );
    // The asset catalog lives only in memory once loaded, and nothing on a
    // hub loads it but this and the catalog tools' own catch-up
    // (`catalog::ensure_fresh`). Off the runtime (it runs git), never fatal:
    // a missing checkout or a parse problem is the catalog's, not the hub's,
    // and Assets on a paired client shows it at its next Refresh.
    let catalog_store = Arc::clone(&store);
    tokio::task::spawn_blocking(move || {
        match fleet_core::service::catalog::ensure_fresh(&catalog_store) {
            Ok(()) => {}
            Err(e) => tracing::warn!(error = %e.message, "loading the asset catalog failed"),
        }
    });
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        commit = crate::ready::COMMIT,
        build = crate::ready::BUILD_ID,
        public = ?r.public_url,
        bind = %r.bind,
        port = r.port,
        local_host = r.local_host,
        operator_host = %r.operator_host,
        tls = r.tls.as_str(),
        "fleet-hub serving"
    );

    // Cancelled on shutdown, below, so both ticks stop between passes rather
    // than being torn down along with the SSH masters they may still be
    // using mid-pass (issue #144). One token for both: SIGTERM has no reason
    // to stop them at different times.
    let ticks_cancel = CancellationToken::new();
    // Pin started_at to the serve start, not to the first fleet_health.
    let _ = fleet_core::service::tick::tick_stats();
    let reconcile_handle = fleet_core::service::tick::spawn_reconcile_tick(
        Arc::clone(&store),
        Arc::clone(&ssh),
        ticks_cancel.clone(),
    );
    // Readiness for `healthcheck --ready` (fleet-updater's gate): written only
    // from here on, after the store migrated and the listener bound, and
    // removed when the ticks stop.
    let schema = store.lock().ok().and_then(|s| s.schema_version().ok());
    let ready_handle = crate::ready::spawn_writer(
        r.data_dir.clone(),
        crate::ready::Facts {
            schema,
            started_at: fleet_core::service::tick::tick_stats().started_at(),
            reconcile_enabled: reconcile_handle.is_some(),
        },
        ticks_cancel.clone(),
    );
    let usage_cache = Arc::new(Mutex::new(
        fleet_core::service::account_usage::UsageCache::new(),
    ));
    let usage_handle = fleet_core::service::tick::spawn_account_usage_tick(
        Arc::clone(&store),
        Arc::clone(&ssh),
        usage_cache,
        // The same bus the store publishes to: `account_usage:updated` is a
        // tick-borne event, not a store write, and a client following
        // `/events` wants it like any other.
        Arc::clone(&bus) as Arc<dyn EventBus>,
        ticks_cancel.clone(),
    );
    // Hub↔hub federation: one exchange loop per dialer link in state.db,
    // rescanned every 5 s so a CLI `peer add` / `peer remove` lands without
    // a restart. Stopped with the ticks.
    let peer_handle = fleet_core::service::peer::supervisor::spawn_peer_supervisor(
        Arc::clone(&store),
        Arc::clone(&ssh),
        Arc::new(fleet_core::http_client::TcpTransport),
        ticks_cancel.clone(),
    );
    // Trackers (work graph M3.3): the hub owns its fleet, so it syncs them
    // (`work.sync_interval_secs`, `0` = off). A paired desktop never does.
    // `via_host` / `via_cli` trackers (M6) run `curl` / `gh` on a host over
    // the hub's own SSH.
    let tracker_net = fleet_core::service::trackers::TrackerNet::real(Some(
        Arc::clone(&ssh) as Arc<dyn fleet_core::ssh::SshExec>
    ))
    .with_e2e_override(tracker_override.as_deref())?;
    if let Some(port) = tracker_override.as_deref() {
        tracing::warn!(
            port,
            "TEST BUILD: Jira Cloud trackers are served by the e2e fake tracker on 127.0.0.1"
        );
    }
    fleet_core::service::trackers::install_default_net(tracker_net);
    let tracker_handle = fleet_core::service::trackers::sync::spawn_tracker_sync(
        Arc::clone(&store),
        fleet_core::service::trackers::default_net(),
        ticks_cancel.clone(),
    );
    // Missions (orchestration O4–O8): the hub owns the store, so its loop
    // runs here, each mission under its lease (`orchestrator.enabled` is the
    // kill switch). Stopped with the ticks.
    let mission_handle = fleet_core::service::work::orchestrate::spawn_mission_tick(
        fleet_core::service::work::orchestrate::Deps {
            store: Arc::clone(&store),
            ssh: Arc::clone(&ssh),
            reg: Arc::clone(&reg),
            net: fleet_core::service::trackers::default_net(),
        },
        ticks_cancel.clone(),
    );
    // Routines (redesign 8.5): the scheduler, each routine under its lease;
    // Pause all stops it. Stopped with the ticks.
    let routine_handle = fleet_core::service::routines::spawn_routine_tick(
        fleet_core::service::routines::Deps::live(
            Arc::clone(&store),
            Arc::clone(&ssh),
            Arc::clone(&reg),
        ),
        ticks_cancel.clone(),
    );
    // Assets S1a: rescan stale hosts' assets without anyone pressing Scan.
    // The hub owns its fleet, so it runs this tick (`catalog.scan_check_secs`,
    // `0` = off), exactly like the tracker sync above. Stopped with the ticks.
    let catalog_scan_handle = fleet_core::service::catalog::scan_tick::spawn_catalog_scan_tick(
        Arc::clone(&store),
        Arc::clone(&ssh),
        ticks_cancel.clone(),
    );
    // A daily consistent copy of `state.db` under `<data>/backups`, the
    // newest 14 kept, unless a newer backup already exists (hardening
    // survey 2026-10-26). Stopped with the ticks.
    let backup_handle = fleet_core::service::hub_storage::spawn_backup_tick(
        r.data_dir.clone(),
        ticks_cancel.clone(),
    );
    // Application updates (update design S4): re-read the signed release
    // channel every `update.check_interval_secs`, and record this hub's own
    // build as `hub:self`. Stopped with the ticks.
    let update_handle = fleet_core::service::update::spawn_refresh_tick(
        Arc::clone(&store),
        fleet_core::service::update::HubSelf {
            version: env!("CARGO_PKG_VERSION").to_string(),
            commit: crate::ready::COMMIT.to_string(),
            build_id: crate::ready::BUILD_ID.to_string(),
        },
        ticks_cancel.clone(),
    );

    // A deadlock on the store's lock is the one failure the select below
    // cannot see (it parks the runtime's workers), so an OS thread watches
    // for it and exits the process. Once a stop is under way it also ends a
    // stop that overruns STOP_LIMIT.
    report_last_stall(&r.data_dir);
    let stall_watch = spawn_store_stall_watchdog(Arc::clone(&store), r.data_dir.clone());

    // Stop on a signal, but also when the hub can no longer serve: the
    // control API task ended on its own (a listener that failed to start, a
    // server error, a panic), or the store's writer lock is poisoned (a panic
    // held it, and every write now fails). Either used to leave a process
    // that looked alive and did nothing; exiting non-zero lets the
    // supervisor (systemd `Restart=on-failure`, Docker's restart policy)
    // start a working one.
    let mut serve_task = serve_task;
    let mut failure: Option<String> = None;
    tokio::select! {
        r = wait_for_signal() => {
            let sig = r?;
            tracing::info!(signal = sig, "fleet-hub stopping");
        }
        r = &mut serve_task => {
            let why = match r {
                Ok(()) => "the control API stopped unexpectedly".to_string(),
                Err(e) => format!("the control API task failed: {e}"),
            };
            tracing::error!("{why}; fleet-hub stopping");
            failure = Some(why);
        }
        () = watch_store_poison(&store, STORE_POISON_CHECK) => {
            let why = "the store lock is poisoned (a panic held it); every write would fail".to_string();
            tracing::error!("{why}; fleet-hub stopping");
            failure = Some(why);
        }
    }
    // The watchdog keeps watching through the stop, and ends one that
    // overruns STOP_LIMIT: a stuck worker can keep the drain's timers from
    // ever firing.
    stall_watch.store(true, std::sync::atomic::Ordering::Relaxed);
    // Cancel the ticks BEFORE tearing down the MCP server below: cancellation
    // is only observed between passes, so cancelling here is strictly safe
    // (it does not abort a pass already in flight) and it stops a new pass
    // from starting during the drain. That matters because `/agent`
    // websockets are served by the same axum app `shutdown` tears down — an
    // in-flight pass otherwise keeps its SSH masters but loses every
    // fleet-agent connection mid-drain. This way the in-flight pass gets the
    // drain window plus TICK_SHUTDOWN_TIMEOUT below, with agent connections
    // still up.
    ticks_cancel.cancel();
    shutdown.cancel();
    // Control's cards that nobody answered live in memory only, and Control
    // was told not to retry: tell it they are gone, into the deferred queue,
    // which is durable (review w49-3). Bounded, so a stuck write cannot hold
    // the stop.
    if tokio::time::timeout(CONFIRMS_AT_STOP_TIMEOUT, confirms_at_stop.end_for_stop())
        .await
        .is_err()
    {
        tracing::warn!("telling Control about its unanswered cards did not finish in time");
    }
    // Let in-flight requests drain before tearing down what they use.
    if !serve_task.is_finished() {
        match tokio::time::timeout(DRAIN_TIMEOUT, serve_task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "control API task ended abnormally"),
            Err(_) => tracing::warn!(
                timeout_secs = DRAIN_TIMEOUT.as_secs(),
                "in-flight requests did not drain in time; exiting anyway"
            ),
        }
    }
    // The hub-daemon spec's SIGTERM promise (docs/superpowers/specs/2026-09-17-hub-daemon-design.md):
    // the current reconcile pass finishes, then the loop exits. Await the
    // (already-cancelled, above) ticks' handles, bounded, BEFORE tearing down
    // the SSH masters a pass in flight might still be using.
    let mut tick_handles = Vec::new();
    if let Some(h) = reconcile_handle {
        tick_handles.push(h);
    }
    tick_handles.push(usage_handle);
    tick_handles.push(peer_handle);
    tick_handles.push(ready_handle);
    tick_handles.push(update_handle);
    tick_handles.push(backup_handle);
    tick_handles.push(mission_handle);
    tick_handles.push(routine_handle);
    if let Some(h) = tracker_handle {
        tick_handles.push(h);
    }
    if let Some(h) = catalog_scan_handle {
        tick_handles.push(h);
    }
    await_ticks(tick_handles, TICK_SHUTDOWN_TIMEOUT).await;
    // A stale-content refresh still sleeping (or mid-host) must not outlive
    // the SSH masters it would use.
    reprovision.abort();
    tunnels.stop_all();
    ssh.shutdown_all();
    match failure {
        None => Ok(ExitCode::SUCCESS),
        Some(why) => Err(why),
    }
}

/// How long `serve` waits for in-flight requests after a stop signal.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long `serve` waits, after cancelling the reconcile/usage ticks, for
/// their in-flight passes to finish before tearing down the SSH masters they
/// might still be using anyway. Same order of magnitude as [`DRAIN_TIMEOUT`]
/// — a pass this slow is already unusual, and `ssh.shutdown_all()` cannot
/// wait forever on process shutdown.
const TICK_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Await every tick's `JoinHandle`, bounded by `timeout`: a single stuck
/// pass cannot block shutdown forever. Logs at warn (and proceeds) when the
/// bound is hit, and when a tick task itself panicked.
async fn await_ticks(handles: Vec<tokio::task::JoinHandle<()>>, timeout: std::time::Duration) {
    let join_all = async {
        for h in handles {
            if let Err(e) = h.await {
                tracing::warn!(error = %e, "a background tick task panicked");
            }
        }
    };
    if tokio::time::timeout(timeout, join_all).await.is_err() {
        tracing::warn!(
            timeout_secs = timeout.as_secs(),
            "reconcile/usage ticks did not finish their in-flight pass within the timeout; \
             tearing down SSH masters anyway"
        );
    }
}

/// A state.db copied from a desktop can carry `mcp.confirm_destructive=true`;
/// on a hub every destructive tool then waits for the owner's paired device
/// to approve it (`answer_mcp_confirm`). Say so once at startup (no
/// behaviour change).
fn warn_if_confirm_destructive(store: &Mutex<Store>) {
    let on = store
        .lock()
        .ok()
        .and_then(|s| mcp::settings::McpSettings::read(&s).ok())
        .is_some_and(|m| m.confirm_destructive);
    if on {
        tracing::warn!(
            setting = "mcp.confirm_destructive",
            "mcp.confirm_destructive is on: every destructive tool waits for the owner's paired \
             device to approve it; turn the setting off if no device answers"
        );
    }
}

/// How often the hub looks for confirmation requests that expired.
const CONFIRM_EXPIRY_CHECK: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the stop path waits for the notes about unanswered cards.
const CONFIRMS_AT_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Every `every`, drop expired confirmation requests and, when any went,
/// emit `confirm:changed` so every device re-reads the queue.
async fn announce_expired_confirms(
    confirms: Arc<fleet_core::mcp::guard::PendingConfirms>,
    bus: Arc<BroadcastEventBus>,
    every: std::time::Duration,
) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if confirms.prune_expired() > 0 {
            bus.confirm_changed();
        }
    }
}

/// How often `serve` checks whether the store's lock is poisoned.
const STORE_POISON_CHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolves once `store`'s lock is poisoned, checking every `every`.
async fn watch_store_poison<T>(store: &Mutex<T>, every: std::time::Duration) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if store.is_poisoned() {
            return;
        }
    }
}

/// How long the store's lock may go without a single waiter getting through
/// before the hub gives up on it. No pass holds the lock for seconds, let
/// alone minutes: a lock nobody could take for this long is held by a task
/// that will never release it.
const STORE_STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

/// How often the stall watchdog takes the store's lock, and checks that it
/// got it.
const STORE_STALL_CHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a stop may take, from the moment it begins, before the watchdog
/// ends the process itself: the drain and the ticks' bounded waits, plus
/// slack. Past that, a worker is stuck and the runtime's timers may never
/// fire (review 20 w03-2).
const STOP_LIMIT: std::time::Duration =
    std::time::Duration::from_secs(DRAIN_TIMEOUT.as_secs() + TICK_SHUTDOWN_TIMEOUT.as_secs() + 15);

/// The file a stall exit leaves in the data dir, for the next start to log
/// (and so to reach the error reports, which the stuck store could not).
const LAST_STALL_FILE: &str = "last-store-stall.json";

/// Why the stall watchdog gave up on the process.
#[derive(Debug, PartialEq, Eq)]
enum Stall {
    /// No waiter took the store's lock for the whole limit.
    Stuck,
    /// A stop began and the process is still alive past [`STOP_LIMIT`].
    StopOverran,
}

/// Blocks until the counter `progress` reads has not moved for `needed`
/// checks in a row (every `every`): [`Stall::Stuck`]; or until `stopping`
/// has been set for `stop_needed` checks: [`Stall::StopOverran`]. It
/// measures progress, not occupancy (review 20 w03-1): a lock busy at nearly
/// every instant but still changing hands is not stuck, and only a lock no
/// waiter gets for the whole limit is. It counts checks rather than reading
/// a clock, so a suspended process or a clock that jumps is not mistaken
/// for a stall.
fn wait_for_stall(
    mut progress: impl FnMut() -> u64,
    needed: u128,
    every: std::time::Duration,
    stopping: &std::sync::atomic::AtomicBool,
    stop_needed: u128,
) -> Stall {
    let (mut last, mut still, mut stopped_for) = (progress(), 0u128, 0u128);
    loop {
        std::thread::sleep(every);
        if stopping.load(std::sync::atomic::Ordering::Relaxed) {
            stopped_for += 1;
            if stopped_for >= stop_needed {
                return Stall::StopOverran;
            }
        }
        let now = progress();
        if now != last {
            (last, still) = (now, 0);
            continue;
        }
        still += 1;
        if still >= needed {
            return Stall::Stuck;
        }
    }
}

/// Checks in `limit` at one per `every`, at least one.
fn checks(limit: std::time::Duration, every: std::time::Duration) -> u128 {
    (limit.as_millis() / every.as_millis().max(1)).max(1)
}

/// Starts a thread that takes and drops `lock` over and over, a pause of
/// `every` between, counting each time it got it. A poisoned lock counts as
/// got: it is not held, and [`watch_store_poison`] is the one that ends the
/// hub then. The thread ends once the returned counter is dropped.
fn spawn_lock_probe<T: Send + 'static>(
    lock: Arc<Mutex<T>>,
    every: std::time::Duration,
) -> std::io::Result<Arc<std::sync::atomic::AtomicU64>> {
    let got = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let count = Arc::clone(&got);
    std::thread::Builder::new()
        .name("store-stall-probe".into())
        .spawn(move || {
            // Ends once nobody reads the count any more.
            while Arc::strong_count(&count) > 1 {
                drop(lock.lock());
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(every);
            }
        })?;
    Ok(got)
}

/// Exit the process when the store's lock is stuck: held by a task that never
/// releases it (2026-11-12: a second `lock()` on the thread already holding
/// it, a std mutex's deadlock). Every other task then parks on the same lock,
/// the runtime's workers with them, and the hub answers nothing, logs nothing
/// and never exits; that day it stayed so for ten hours, until a person
/// restarted it. Nothing on the runtime can notice, [`watch_store_poison`]
/// included, so this runs on a thread of its own and ends the process itself:
/// there is no graceful stop to run on workers that are parked. Status 1, as
/// for the other "can no longer serve" exits, so the restart policy starts a
/// fresh hub. Set the returned flag when a stop begins: the watchdog keeps
/// watching, and also ends a stop that overruns [`STOP_LIMIT`]. A stall exit
/// writes [`LAST_STALL_FILE`] first, naming the lock's holder where
/// `ipc_error::lock` knows it ([`report_last_stall`] logs it on the next
/// start).
fn spawn_store_stall_watchdog(
    store: Arc<Mutex<Store>>,
    data_dir: std::path::PathBuf,
) -> Arc<std::sync::atomic::AtomicBool> {
    let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&stopping);
    let progress = match spawn_lock_probe(Arc::clone(&store), STORE_STALL_CHECK) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "could not start the store stall probe; a deadlocked store will not restart the hub");
            return stopping;
        }
    };
    let spawned = std::thread::Builder::new()
        .name("store-stall-watchdog".into())
        .spawn(move || {
            let verdict = wait_for_stall(
                || progress.load(std::sync::atomic::Ordering::Relaxed),
                checks(STORE_STALL_LIMIT, STORE_STALL_CHECK),
                STORE_STALL_CHECK,
                &flag,
                checks(STOP_LIMIT, STORE_STALL_CHECK),
            );
            match verdict {
                Stall::Stuck => {
                    let holder = fleet_core::ipc_error::lock_holder(&store);
                    let holder_text = holder.as_deref().unwrap_or("unknown");
                    tracing::error!(
                        limit_secs = STORE_STALL_LIMIT.as_secs(),
                        holder = holder_text,
                        "the store lock has not been taken for {}s: a task is stuck holding it \
                         ({holder_text}) and nothing can read or write; fleet-hub exiting so its \
                         supervisor starts a working one",
                        STORE_STALL_LIMIT.as_secs()
                    );
                    let note = serde_json::json!({
                        "at": std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| d.as_secs()),
                        "limit_secs": STORE_STALL_LIMIT.as_secs(),
                        "holder": holder,
                    });
                    let _ = std::fs::write(data_dir.join(LAST_STALL_FILE), note.to_string());
                }
                Stall::StopOverran => tracing::error!(
                    limit_secs = STOP_LIMIT.as_secs(),
                    "fleet-hub has been stopping for {}s: a task is stuck; exiting now",
                    STOP_LIMIT.as_secs()
                ),
            }
            std::process::exit(1);
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "could not start the store stall watchdog; a deadlocked store will not restart the hub");
    }
    stopping
}

/// Logs, at error, the note a stall exit of the last run left in `data_dir`
/// (so it reaches the error reports this time), and removes it.
fn report_last_stall(data_dir: &std::path::Path) {
    let path = data_dir.join(LAST_STALL_FILE);
    let Ok(note) = std::fs::read_to_string(&path) else {
        return;
    };
    tracing::error!(
        note = %note.trim(),
        "the last fleet-hub run exited because the store lock was stuck"
    );
    let _ = std::fs::remove_file(&path);
}

/// Waits for a stop signal and names it. SIGHUP is logged and ignored: a hub
/// started from a terminal or a tmux pane used to die of it silently (the
/// default action), and a daemon has no use for a hangup.
async fn wait_for_signal() -> Result<&'static str, String> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term =
            signal(SignalKind::terminate()).map_err(|e| format!("install SIGTERM handler: {e}"))?;
        let mut hup =
            signal(SignalKind::hangup()).map_err(|e| format!("install SIGHUP handler: {e}"))?;
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok("SIGINT"),
                _ = term.recv() => return Ok("SIGTERM"),
                _ = hup.recv() => tracing::warn!("SIGHUP received; ignored (stop the hub with SIGTERM)"),
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        Ok("Ctrl-C")
    }
}

/// A hub bound to one specific address (`--bind 100.64.0.1`, as the docs
/// suggest for Tailscale) is not on loopback, yet everything that runs next
/// to it dials `127.0.0.1:<port>`: the CLI (`pair`, `client revoke`, …),
/// `healthcheck` (so fleet-updater rolled back every update) and the hosts'
/// reverse tunnels (review w11-2). The loopback port is forwarded to the
/// bound address, byte for byte (TLS passes through untouched). Not fatal:
/// a loopback port someone else holds is a warning.
async fn spawn_loopback_forward(bind: std::net::IpAddr, port: u16) {
    if bind.is_unspecified() || bind == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
        return;
    }
    let lo = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    match tokio::net::TcpListener::bind(lo).await {
        Ok(l) => {
            tracing::info!(%lo, %bind, "forwarding loopback to the bound address for the CLI, healthcheck and tunnels");
            tokio::spawn(forward_each(l, std::net::SocketAddr::from((bind, port))));
        }
        Err(e) => tracing::warn!(
            %lo, error = %e,
            "could not listen on loopback: the fleet-hub CLI, healthcheck and host tunnels will not reach this hub"
        ),
    }
}

/// Every connection to `listener`, relayed to `target`.
async fn forward_each(listener: tokio::net::TcpListener, target: std::net::SocketAddr) {
    loop {
        match listener.accept().await {
            Ok((mut inbound, _)) => {
                tokio::spawn(async move {
                    match tokio::net::TcpStream::connect(target).await {
                        Ok(mut outbound) => {
                            let _ =
                                tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                        }
                        Err(e) => tracing::debug!(%target, error = %e, "loopback forward failed"),
                    }
                });
            }
            Err(e) => {
                tracing::debug!(error = %e, "loopback accept failed");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The watchdog resolves once a panic has poisoned the store's lock,
    /// and not before. (A `Mutex<()>` stands in for the store: poisoning is
    /// the lock's, whatever it guards.)
    #[tokio::test(start_paused = true)]
    async fn the_store_watchdog_fires_once_the_lock_is_poisoned() {
        let store = Arc::new(Mutex::new(()));
        let every = std::time::Duration::from_secs(5);
        let early = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            watch_store_poison(&store, every),
        )
        .await;
        assert!(early.is_err(), "a healthy store must not trip the watchdog");
        let s2 = Arc::clone(&store);
        let _ = std::thread::spawn(move || {
            let _g = s2.lock().unwrap();
            panic!("poison the store");
        })
        .join();
        assert!(store.is_poisoned());
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            watch_store_poison(&store, every),
        )
        .await
        .expect("a poisoned store must trip the watchdog");
    }

    /// The stall watchdog answers once no waiter got the lock for the
    /// limit: a guard that is never dropped, as in the deadlock of
    /// 2026-11-12, where the async watchdog above could not run at all.
    #[test]
    fn the_stall_watchdog_fires_on_a_lock_that_is_never_released() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let ms = std::time::Duration::from_millis;
        let store = Arc::new(Mutex::new(()));
        let stuck = store.lock().unwrap();
        let got = spawn_lock_probe(Arc::clone(&store), ms(1)).unwrap();
        let stop = AtomicBool::new(false);
        let verdict = wait_for_stall(|| got.load(Ordering::Relaxed), 20, ms(1), &stop, u128::MAX);
        assert_eq!(verdict, Stall::Stuck);
        drop(stuck);
    }

    /// A lock that is busy nearly all the time but keeps changing hands is
    /// not a stall (review 20 w03-1): here a holder keeps it for 4 of
    /// every ~4.5 ms, and the limit is 100 checks without a waiter getting
    /// it.
    /// The watch runs until the hub stops, and then ends a stop that
    /// overruns its limit.
    #[test]
    fn the_stall_watchdog_leaves_a_saturated_lock_alone() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let ms = std::time::Duration::from_millis;
        let store = Arc::new(Mutex::new(()));
        let done = Arc::new(AtomicBool::new(false));
        let (s2, d2) = (Arc::clone(&store), Arc::clone(&done));
        let holder = std::thread::spawn(move || {
            while !d2.load(Ordering::Relaxed) {
                let g = s2.lock().unwrap();
                std::thread::sleep(ms(4));
                drop(g);
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
        });
        let got = spawn_lock_probe(Arc::clone(&store), ms(1)).unwrap();
        let stop = AtomicBool::new(false);
        let mut checks_seen = 0u32;
        let verdict = wait_for_stall(
            || {
                checks_seen += 1;
                if checks_seen == 400 {
                    stop.store(true, Ordering::Relaxed);
                }
                got.load(Ordering::Relaxed)
            },
            100,
            ms(1),
            &stop,
            10,
        );
        done.store(true, Ordering::Relaxed);
        holder.join().unwrap();
        assert_eq!(
            verdict,
            Stall::StopOverran,
            "a lock that changes hands is not stuck"
        );
        assert!(checks_seen >= 400, "it watched until the hub stopped");
    }

    /// The pure rule: a counter that moves now and then, however rarely
    /// within the limit, is not a stall; one that stops moving fires at
    /// exactly the limit; and a stop that overruns fires too.
    #[test]
    fn the_stall_rule_counts_checks_without_progress() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let none = std::time::Duration::ZERO;
        let stop = AtomicBool::new(false);
        let mut n = 0u64;
        let verdict = wait_for_stall(
            || {
                n += 1;
                if n == 5000 {
                    stop.store(true, Ordering::Relaxed);
                }
                n / 99
            },
            100,
            none,
            &stop,
            1,
        );
        assert_eq!(verdict, Stall::StopOverran);
        assert!(n >= 5000);
        let (stop, mut n) = (AtomicBool::new(false), 0u32);
        let verdict = wait_for_stall(
            || {
                n += 1;
                7
            },
            100,
            none,
            &stop,
            u128::MAX,
        );
        // One read to start from, then 100 checks without a change.
        assert!(verdict == Stall::Stuck && n == 101);
        // A poisoned lock still counts as got: the poison watchdog's case.
        let store = Arc::new(Mutex::new(()));
        let s3 = Arc::clone(&store);
        let _ = std::thread::spawn(move || {
            let _g = s3.lock().unwrap();
            panic!("poison the store");
        })
        .join();
        assert!(store.is_poisoned());
        let got =
            spawn_lock_probe(Arc::clone(&store), std::time::Duration::from_millis(1)).unwrap();
        let stop = AtomicBool::new(true);
        let verdict = wait_for_stall(
            || got.load(Ordering::Relaxed),
            20,
            std::time::Duration::from_millis(1),
            &stop,
            100,
        );
        assert_eq!(verdict, Stall::StopOverran, "a poisoned lock is not stuck");
    }

    /// A stall exit's note is logged by the next start and removed.
    #[test]
    fn the_last_stall_note_is_read_once() {
        let dir = tempfile::tempdir().unwrap();
        report_last_stall(dir.path());
        std::fs::write(dir.path().join(LAST_STALL_FILE), r#"{"holder":null}"#).unwrap();
        report_last_stall(dir.path());
        assert!(!dir.path().join(LAST_STALL_FILE).exists());
    }

    #[test]
    fn backup_names_match_backup_sh() {
        // 2026-09-30T10:12:00Z
        assert_eq!(utc_stamp(1_790_763_120), "20260930-101200");
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(1_709_164_799), "20240228-235959");
        // Before 1970: the day and the time of day floor, not truncate.
        assert_eq!(utc_stamp(-1), "19691231-235959");
        let dir = tempfile::tempdir().unwrap();
        let first = default_backup_path(dir.path(), "pre-0.3.4", 1_790_763_120);
        assert_eq!(first, dir.path().join("pre-0.3.4-20260930-101200.db"));
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(
            default_backup_path(dir.path(), "pre-0.3.4", 1_790_763_120),
            dir.path().join("pre-0.3.4-20260930-101200-1.db")
        );
    }

    #[test]
    fn backup_refuses_a_bad_prefix_before_touching_anything() {
        let dir = tempfile::tempdir().unwrap();
        let opts = HubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let err = backup(&opts, &HashMap::new(), None, "../evil", false).unwrap_err();
        assert!(err.contains("--prefix"), "{err}");
        assert!(!dir.path().join("backups").exists());
    }

    /// w76-8: `--to DIR` writes the default name, with `--prefix`, inside it.
    #[test]
    fn backup_to_a_directory_takes_the_default_name_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        drop(
            fleet_core::store::Store::open_with_bus(
                &dir.path().join("state.db"),
                std::sync::Arc::new(fleet_core::events::NoopEventBus),
            )
            .unwrap(),
        );
        let out = tempfile::tempdir().unwrap();
        let opts = HubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        backup(
            &opts,
            &HashMap::new(),
            Some(out.path().to_path_buf()),
            "nightly",
            false,
        )
        .unwrap();
        let names: Vec<String> = std::fs::read_dir(out.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(
            names[0].starts_with("nightly-") && names[0].ends_with(".db"),
            "{names:?}"
        );
    }

    fn resolved(local_host: bool) -> Resolved {
        Resolved {
            data_dir: "/unused".into(),
            bind: "0.0.0.0".parse().unwrap(),
            port: 4190,
            public_url: Some("https://fleet.example.com".into()),
            allowed_hosts: vec!["b.example.com:8443".into(), "fleet.example.com".into()],
            allowed_hosts_explicit: vec!["b.example.com:8443".into()],
            local_host,
            operator_host: "devbox".into(),
            allow_plaintext: false,
            log_dir: "/unused/logs".into(),
            tls: crate::config::TlsMode::Off,
            tls_cert: None,
            tls_key: None,
        }
    }

    /// A file-backed store (the in-memory constructor is core-test-only);
    /// the `TempDir` must outlive the store.
    fn store_with_local_row() -> (tempfile::TempDir, Mutex<Store>) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open_with_bus(&dir.path().join("state.db"), Arc::new(NoopEventBus)).unwrap();
        s.insert_host("local", None).unwrap();
        s.insert_host("devbox", Some("devbox")).unwrap();
        (dir, Mutex::new(s))
    }

    #[test]
    fn persist_writes_hub_settings_and_hides_a_copied_local_row() {
        let (_dir, store) = store_with_local_row();
        persist(&store, &resolved(false)).unwrap();
        let s = store.lock().unwrap();
        let get = |k: &str| s.get_setting(k).unwrap();
        assert_eq!(get(mcp::SETTING_ENABLED).as_deref(), Some("true"));
        assert_eq!(get(mcp::SETTING_PORT).as_deref(), Some("4190"));
        assert_eq!(get(SETTING_BIND).as_deref(), Some("0.0.0.0"));
        assert_eq!(
            get(SETTING_PUBLIC_URL).as_deref(),
            Some("https://fleet.example.com")
        );
        assert_eq!(
            get(SETTING_ALLOWED_HOSTS).as_deref(),
            Some("b.example.com:8443")
        );
        assert_eq!(get(SETTING_LOCAL_HOST).as_deref(), Some("false"));
        assert_eq!(get(SETTING_ALLOW_PLAINTEXT).as_deref(), Some("false"));
        assert_eq!(
            get(fleet_core::service::operator::SETTING_OPERATOR_HOST).as_deref(),
            Some("devbox"),
            "the operator's home is saved like every other resolved value"
        );
        let local = s.get_host_row("local").unwrap().unwrap();
        assert!(local.hidden);
        assert!(!s.get_host_row("devbox").unwrap().unwrap().hidden);
    }

    #[test]
    fn persist_marks_a_copied_local_row_unreachable() {
        let (_dir, store) = store_with_local_row();
        {
            // As copied from a desktop: `local` was reachable there.
            let s = store.lock().unwrap();
            s.update_host_probe("local", true, Some("2.1.0"), Some("3.4"), 1234)
                .unwrap();
            s.update_host_probe("devbox", true, None, None, 1).unwrap();
        }
        persist(&store, &resolved(false)).unwrap();
        let s = store.lock().unwrap();
        let local = s.get_host_row("local").unwrap().unwrap();
        assert!(local.hidden);
        assert!(!local.reachable, "health and usage polling skip it");
        assert_eq!(local.claude_version.as_deref(), Some("2.1.0"));
        assert_eq!(local.last_pinged_at, Some(1234));
        assert!(s.get_host_row("devbox").unwrap().unwrap().reachable);
    }

    /// A live session row on `host`, as a desktop's `state.db` carries it.
    /// `upsert_bg_session` because it is the store's public writer (see
    /// `demo.rs`); the retire covers every kind.
    fn live_session(s: &Store, host: &str, name: &str) -> i64 {
        s.upsert_bg_session(host, name, None, &format!("{name}-id"), None, 1, "bg", 0)
            .unwrap()
    }

    #[test]
    fn persist_retires_sessions_left_on_a_copied_local_row() {
        let (_dir, store) = store_with_local_row();
        let (on_local, on_devbox) = {
            let s = store.lock().unwrap();
            (
                live_session(&s, "local", "a"),
                live_session(&s, "devbox", "b"),
            )
        };
        persist(&store, &resolved(false)).unwrap();
        let s = store.lock().unwrap();
        let row = s.get_session_by_id(on_local).unwrap().unwrap();
        assert_eq!(row.status, "ghost", "nothing probes `local` here");
        assert_eq!(
            row.lost_reason.as_deref(),
            Some(fleet_core::service::hub::LOST_LOCAL_DISABLED)
        );
        let other = s.get_session_by_id(on_devbox).unwrap().unwrap();
        assert_ne!(other.status, "ghost");
    }

    #[test]
    fn persist_with_a_local_host_leaves_its_sessions_alone() {
        let (_dir, store) = store_with_local_row();
        let id = live_session(&store.lock().unwrap(), "local", "a");
        persist(&store, &resolved(true)).unwrap();
        let s = store.lock().unwrap();
        assert_ne!(s.get_session_by_id(id).unwrap().unwrap().status, "ghost");
    }

    #[test]
    fn a_routable_bind_flag_is_checked_against_the_stored_public_url() {
        // `init --public-url https://…` stored the URL; a later
        // `serve --bind 0.0.0.0` must see it before the plaintext check.
        let dir = tempfile::tempdir().unwrap();
        {
            let s =
                Store::open_with_bus(&dir.path().join("state.db"), Arc::new(NoopEventBus)).unwrap();
            s.set_setting(SETTING_PUBLIC_URL, "https://fleet.example.com")
                .unwrap();
        }
        let opts = HubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            bind: Some("0.0.0.0".into()),
            ..HubOptions::default()
        };
        let (r, _store) =
            resolve_with_store(&opts, &HashMap::new(), Arc::new(NoopEventBus)).unwrap();
        assert_eq!(r.public_url.as_deref(), Some("https://fleet.example.com"));
    }

    /// Review w11-2: the loopback port reaches a hub bound elsewhere.
    #[tokio::test]
    async fn the_loopback_forward_relays_to_the_bound_address() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let hub = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let target = hub.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut c, _) = hub.accept().await.unwrap();
            let mut buf = [0u8; 4];
            c.read_exact(&mut buf).await.unwrap();
            c.write_all(b"pong").await.unwrap();
        });
        let lo = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let lo_addr = lo.local_addr().unwrap();
        tokio::spawn(forward_each(lo, target));
        let mut c = tokio::net::TcpStream::connect(lo_addr).await.unwrap();
        c.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        c.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        // Nothing to forward for a hub that is on loopback already.
        spawn_loopback_forward("0.0.0.0".parse().unwrap(), 1).await;
        spawn_loopback_forward("127.0.0.1".parse().unwrap(), 1).await;
    }

    #[test]
    fn token_ignores_a_stored_plaintext_bind() {
        // `serve --bind 100.64.0.1 --allow-plaintext` persisted `hub.bind`;
        // `token show` serves nothing, so it must not demand the flag.
        let dir = tempfile::tempdir().unwrap();
        {
            let s =
                Store::open_with_bus(&dir.path().join("state.db"), Arc::new(NoopEventBus)).unwrap();
            s.set_setting(SETTING_BIND, "100.64.0.1").unwrap();
        }
        let opts = HubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            ..HubOptions::default()
        };
        assert!(token(&opts, &HashMap::new(), false).is_ok());
    }

    #[test]
    fn a_persisted_plaintext_allowance_survives_a_bare_resolve() {
        // `serve --bind 0.0.0.0 --allow-plaintext` persists; a later bare
        // `serve` against the same data dir must not be refused.
        let (dir, store) = store_with_local_row();
        let mut r = resolved(false);
        r.public_url = None;
        r.allowed_hosts = vec![];
        r.allowed_hosts_explicit = vec![];
        r.allow_plaintext = true;
        persist(&store, &r).unwrap();
        assert_eq!(
            store
                .lock()
                .unwrap()
                .get_setting(SETTING_ALLOW_PLAINTEXT)
                .unwrap()
                .as_deref(),
            Some("true")
        );
        let opts = HubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            ..HubOptions::default()
        };
        let (back, _s) =
            resolve_with_store(&opts, &HashMap::new(), Arc::new(NoopEventBus)).unwrap();
        assert!(back.allow_plaintext);
        assert_eq!(back.bind.to_string(), "0.0.0.0");
        // And `FLEET_HUB_ALLOW_PLAINTEXT=0` turns it off again.
        let off: HashMap<String, String> =
            [("FLEET_HUB_ALLOW_PLAINTEXT".to_string(), "0".to_string())].into();
        assert!(resolve_with_store(&opts, &off, Arc::new(NoopEventBus)).is_err());
    }

    #[test]
    fn agent_token_mints_for_an_agent_host_and_refuses_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        {
            let s = Store::open_with_bus(&db, Arc::new(NoopEventBus)).unwrap();
            s.insert_host("laptop", Some("laptop")).unwrap();
            s.set_host_transport("laptop", "agent").unwrap();
            s.insert_host("mefistos", Some("mefistos")).unwrap();
        }
        let opts = HubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            ..HubOptions::default()
        };
        assert!(agent_token(&opts, &HashMap::new(), "laptop", false).is_ok());
        let first = Store::open_read_only(&db)
            .unwrap()
            .get_host_token("laptop")
            .unwrap()
            .expect("minted and saved");
        assert!(agent_token(&opts, &HashMap::new(), "laptop", true).is_ok());
        let rotated = Store::open_read_only(&db)
            .unwrap()
            .get_host_token("laptop")
            .unwrap()
            .unwrap();
        assert_ne!(rotated.token, first.token);

        let err = agent_token(&opts, &HashMap::new(), "mefistos", false).unwrap_err();
        assert!(err.contains("not an agent host"), "{err}");
        assert!(agent_token(&opts, &HashMap::new(), "nobody", false).is_err());
        let missing = HubOptions {
            data_dir: Some(dir.path().join("elsewhere")),
            ..HubOptions::default()
        };
        assert!(agent_token(&missing, &HashMap::new(), "laptop", false).is_err());
        assert!(!dir.path().join("elsewhere").exists());
    }

    #[test]
    fn host_token_mode_flips_a_readonly_token_back_to_full() {
        // The command that exists because `/agent` refuses a `readonly`
        // token and rotating keeps the mode: a hub operator with no desktop
        // has to be able to set it back.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        {
            let s = Store::open_with_bus(&db, Arc::new(NoopEventBus)).unwrap();
            s.insert_host("laptop", Some("laptop")).unwrap();
            s.set_host_transport("laptop", "agent").unwrap();
            s.upsert_host_token("laptop", "t0").unwrap();
            s.set_host_token_mode("laptop", "readonly").unwrap();
            s.insert_host("untokened", Some("untokened")).unwrap();
        }
        let opts = HubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            ..HubOptions::default()
        };
        let mode_of = |host: &str| {
            Store::open_read_only(&db)
                .unwrap()
                .get_host_token(host)
                .unwrap()
                .map(|t| t.mode)
        };
        assert_eq!(mode_of("laptop").as_deref(), Some("readonly"));

        assert!(host_token_mode(&opts, &HashMap::new(), "laptop", "full").is_ok());
        assert_eq!(mode_of("laptop").as_deref(), Some("full"));
        // The token itself is untouched: this is not a rotation, so an agent
        // already holding it keeps working.
        assert_eq!(
            Store::open_read_only(&db)
                .unwrap()
                .get_host_token("laptop")
                .unwrap()
                .unwrap()
                .token,
            "t0"
        );

        // And back, so it is the mode that is set rather than a one-way fix.
        assert!(host_token_mode(&opts, &HashMap::new(), "laptop", "readonly").is_ok());
        assert_eq!(mode_of("laptop").as_deref(), Some("readonly"));

        // An unknown mode is refused by name, and changes nothing.
        let err = host_token_mode(&opts, &HashMap::new(), "laptop", "Full").unwrap_err();
        assert!(err.contains("full") && err.contains("readonly"), "{err}");
        assert_eq!(mode_of("laptop").as_deref(), Some("readonly"));

        // A host with no token at all, and a host that does not exist.
        assert!(host_token_mode(&opts, &HashMap::new(), "untokened", "full").is_err());
        assert!(mode_of("untokened").is_none());
        assert!(host_token_mode(&opts, &HashMap::new(), "nobody", "full").is_err());

        // Like `token` and `agent-token`: never create a data dir or a database.
        let missing = HubOptions {
            data_dir: Some(dir.path().join("elsewhere")),
            ..HubOptions::default()
        };
        assert!(host_token_mode(&missing, &HashMap::new(), "laptop", "full").is_err());
        assert!(!dir.path().join("elsewhere").exists());
    }

    #[test]
    fn token_refuses_a_missing_database_without_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("hub");
        let err = existing_db(&data_dir).unwrap_err();
        assert!(
            err.contains(&data_dir.join("state.db").display().to_string())
                && err.contains("run fleet-hub init first (or pass --data-dir)"),
            "{err}"
        );
        let opts = HubOptions {
            data_dir: Some(data_dir.clone()),
            ..HubOptions::default()
        };
        assert!(token(&opts, &HashMap::new(), false).is_err());
        assert!(token(&opts, &HashMap::new(), true).is_err());
        assert!(!data_dir.exists(), "token created the data dir");
        // Once init has run, the path is accepted.
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(data_dir.join("state.db"), b"").unwrap();
        assert_eq!(existing_db(&data_dir).unwrap(), data_dir.join("state.db"));
    }

    #[test]
    fn ssh_key_derives_from_a_lone_private_key_and_never_regenerates_it() {
        assert_eq!(key_action(true, true), KeyAction::Print);
        assert_eq!(key_action(true, false), KeyAction::Derive);
        assert_eq!(key_action(false, false), KeyAction::Generate);
    }

    #[test]
    fn ssh_key_flags_a_public_key_whose_private_half_is_gone() {
        // Printing it silently invites the operator to install an authorized
        // key this hub cannot authenticate with.
        assert_eq!(key_action(false, true), KeyAction::PrintOrphaned);
        assert!(KeyAction::PrintOrphaned.prints());
        assert!(KeyAction::Print.prints());
    }

    /// An in-memory stream that hands back `first` on its first read, then
    /// fails every read after with `kind` — a deterministic stand-in for a
    /// peer that answers and then resets, independent of any real socket's
    /// RST timing (which is what the fixture below relies on today).
    struct PartialThenError {
        first: Option<Vec<u8>>,
        kind: std::io::ErrorKind,
    }

    impl tokio::io::AsyncRead for PartialThenError {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if let Some(bytes) = self.first.take() {
                buf.put_slice(&bytes);
                return std::task::Poll::Ready(Ok(()));
            }
            std::task::Poll::Ready(Err(std::io::Error::new(self.kind, "peer went away")))
        }
    }

    impl tokio::io::AsyncWrite for PartialThenError {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// `pair::exchange` must keep its original strict behaviour: ANY read
    /// error is a failure, even with bytes already in hand. Before
    /// `tolerate_partial` existed, `write_and_read` had one behaviour shared
    /// by both callers, and this is exactly the case that behaviour got
    /// wrong for `pair` — a reset after partial data used to come back as
    /// `Ok(partial)` instead of the network error.
    #[tokio::test]
    async fn write_and_read_strict_propagates_a_read_error_even_with_bytes_in_hand() {
        let addr: std::net::SocketAddr = "127.0.0.1:4180".parse().unwrap();
        let conn = PartialThenError {
            first: Some(b"partial".to_vec()),
            kind: std::io::ErrorKind::ConnectionReset,
        };
        let e = write_and_read(conn, addr, "GET / HTTP/1.1\r\n\r\n", 1024, false)
            .await
            .expect_err("pair's strict mode must not swallow a read error");
        assert!(e.contains("read from"), "{e}");
    }

    /// The healthcheck probe keeps ITS original tolerance: bytes already read
    /// survive a later read error, which is what lets it read the SSH banner
    /// in `healthcheck_fails_on_a_closed_port_or_a_non_http_answer` below even
    /// though the fixture there resets the connection.
    #[tokio::test]
    async fn write_and_read_tolerant_keeps_bytes_already_read_despite_a_later_error() {
        let addr: std::net::SocketAddr = "127.0.0.1:4180".parse().unwrap();
        let conn = PartialThenError {
            first: Some(b"partial".to_vec()),
            kind: std::io::ErrorKind::ConnectionReset,
        };
        let raw = write_and_read(conn, addr, "GET / HTTP/1.1\r\n\r\n", 1024, true)
            .await
            .expect("the probe's tolerant mode must keep bytes already read");
        assert_eq!(raw, b"partial");
    }

    /// One listener that answers a single request with `reply`, handing back
    /// the raw request it saw.
    fn one_shot(reply: &'static [u8]) -> (std::net::SocketAddr, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = conn.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            conn.write_all(reply).unwrap();
            req
        });
        (addr, server)
    }

    #[tokio::test]
    async fn healthcheck_probes_healthz_and_accepts_the_liveness_body() {
        let (addr, server) = one_shot(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\n\
              content-length: 13\r\nconnection: close\r\n\r\nfleet-hub ok\n",
        );
        let status = probe(addr, HEALTHCHECK_TIMEOUT, false).await.unwrap();
        assert_eq!(status, "HTTP/1.1 200 OK");
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /healthz HTTP/1.1\r\n"), "{req}");
        assert!(
            req.contains(&format!("Host: 127.0.0.1:{}\r\n", addr.port())),
            "{req}"
        );
        assert!(
            !req.to_ascii_lowercase().contains("authorization"),
            "the probe must carry no credential: {req}"
        );
    }

    /// w33-1: a second `serve` on a data dir is refused before it opens
    /// the store, and the lock goes with its holder.
    #[test]
    fn a_data_dir_takes_one_serve() {
        let dir = tempfile::tempdir().unwrap();
        let first = take_serve_lock(dir.path()).unwrap();
        let err = take_serve_lock(dir.path()).unwrap_err();
        assert!(err.contains("another fleet-hub serve"), "{err}");
        assert!(
            !dir.path().join("state.db").exists(),
            "the refusal comes before any store"
        );
        drop(first);
        take_serve_lock(dir.path()).unwrap();
    }

    /// w33-3: a blank `FLEET_HUB_PORT=` / `FLEET_HUB_TLS=` is unset to the
    /// probe as it is to `serve`: it probes the default port in plaintext
    /// (so the failure is "unhealthy", from the dial, not a parse error).
    #[tokio::test]
    async fn healthcheck_reads_a_blank_env_value_as_unset() {
        let env: HashMap<String, String> = [("FLEET_HUB_PORT", ""), ("FLEET_HUB_TLS", " ")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        match healthcheck_probe(None, None, &env).await {
            Ok(_) => {}
            Err(e) => assert!(e.starts_with("unhealthy:"), "{e}"),
        }
        let (addr, server) = one_shot(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\n\
              content-length: 13\r\nconnection: close\r\n\r\nfleet-hub ok\n",
        );
        let status = healthcheck_probe(Some(addr.port()), None, &env)
            .await
            .unwrap();
        assert_eq!(status, "HTTP/1.1 200 OK");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn healthcheck_rejects_a_200_from_an_unrelated_listener() {
        // The old probe passed on any HTTP status line, so any process that
        // happened to hold the port read as a healthy hub.
        let (addr, server) = one_shot(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 5\r\n\
              connection: close\r\n\r\nhello",
        );
        let err = probe(addr, HEALTHCHECK_TIMEOUT, false).await.unwrap_err();
        assert!(err.contains("fleet-hub"), "{err}");
        server.join().unwrap();
    }

    /// Docker's `HEALTHCHECK … --timeout=5s` kills the probe at 5 s, so the
    /// whole connect-write-read sequence must answer inside ONE budget.
    #[tokio::test]
    async fn healthcheck_gives_up_on_a_listener_that_never_answers() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            // Accept and hold: never write, never close.
            std::thread::sleep(std::time::Duration::from_secs(8));
            drop(conn);
        });
        let started = std::time::Instant::now();
        let err = probe(addr, HEALTHCHECK_TIMEOUT, false).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "docker kills the probe at 5 s; this took {elapsed:?} ({err})"
        );
        drop(server);
    }

    /// The three per-operation timeouts each restarted on every read, so a
    /// peer that dripped one byte at a time held the probe open indefinitely.
    #[tokio::test]
    async fn healthcheck_gives_up_within_one_budget_when_the_peer_drips() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            for b in b"HTTP/1.1 200 OK\r\nx: ".iter() {
                if conn.write_all(&[*b]).is_err() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            std::thread::sleep(std::time::Duration::from_secs(5));
        });
        let budget = std::time::Duration::from_millis(300);
        let started = std::time::Instant::now();
        assert!(probe(addr, budget, false).await.is_err());
        let elapsed = started.elapsed();
        assert!(
            elapsed < budget * 4,
            "one budget of {budget:?} must bound the whole probe; took {elapsed:?}"
        );
        drop(server);
    }

    #[tokio::test]
    async fn healthcheck_fails_on_a_closed_port_or_a_non_http_answer() {
        use std::io::Write;
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        assert!(probe(closed, HEALTHCHECK_TIMEOUT, false).await.is_err());

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.write_all(b"SSH-2.0-OpenSSH_9.6\r\n").unwrap();
        });
        let err = probe(addr, HEALTHCHECK_TIMEOUT, false).await.unwrap_err();
        assert!(err.contains("SSH-2.0"), "{err}");
        server.join().unwrap();
    }

    /// The Dockerfile runs `fleet-hub healthcheck` against the hub's own port.
    /// With `FLEET_HUB_TLS=cert` that port speaks only TLS, so a probe that
    /// cannot must report the container permanently unhealthy — and the TLS
    /// probe must succeed where it does.
    #[tokio::test]
    async fn the_probe_speaks_tls_when_the_hub_does() {
        use fleet_core::events::NoopEventBus;

        let dir = tempfile::tempdir().unwrap();
        let (cert, key, _) = crate::tls::tests::self_signed(dir.path());
        let tls = crate::tls::acceptor(&crate::tls::tests::cert_resolved(cert, key))
            .unwrap()
            .expect("cert mode");

        let store =
            Store::open_with_bus(&dir.path().join("state.db"), Arc::new(NoopEventBus)).unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, task) = mcp::start_with_listener(
            Arc::new(Mutex::new(store)),
            Arc::new(fleet_core::ssh::SshClient::new()),
            fleet_core::cancel::CancellationRegistry::new(),
            Arc::new(fleet_core::service::tunnel::TunnelSupervisor::new()),
            McpGuards::new(Arc::new(|_: &fleet_core::mcp::guard::ConfirmRequest| {})),
            listener,
            "test-token".to_string(),
            vec![],
            None,
            None,
            Some(tls),
        )
        .await
        .unwrap();

        // The TLS probe reaches /healthz despite the certificate naming a
        // public domain rather than 127.0.0.1 (verification is off by design).
        let status = probe(addr, HEALTHCHECK_TIMEOUT, true).await.unwrap();
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");

        // The plaintext probe — today's `fleet-hub healthcheck` — does not.
        let err = probe(addr, HEALTHCHECK_TIMEOUT, false).await.unwrap_err();
        assert!(
            !err.is_empty(),
            "a plaintext probe of a TLS hub must report unhealthy"
        );

        shutdown.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
    }

    /// ... and the other way round: a plaintext hub answers the plaintext
    /// probe, which is the unchanged default.
    #[tokio::test]
    async fn the_plaintext_probe_still_answers_a_plaintext_hub() {
        let (addr, server) = one_shot(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\n\
              content-length: 13\r\nconnection: close\r\n\r\nfleet-hub ok\n",
        );
        assert_eq!(
            probe(addr, HEALTHCHECK_TIMEOUT, false).await.unwrap(),
            "HTTP/1.1 200 OK"
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn healthcheck_resolves_tls_from_the_flag_then_the_env() {
        // No hub is listening, so every call fails — what is asserted is HOW
        // it fails, which says which transport the probe chose.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let env = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        // A bad value is named, from the flag and from the env alike.
        let e = healthcheck(Some(port), Some("yes".into()), &env(&[]))
            .await
            .unwrap_err();
        assert!(e.contains("--tls"), "{e}");
        let e = healthcheck(Some(port), None, &env(&[("FLEET_HUB_TLS", "yes")]))
            .await
            .unwrap_err();
        assert!(e.contains("--tls"), "{e}");
        // The flag beats the env.
        assert!(
            healthcheck(
                Some(port),
                Some("off".into()),
                &env(&[("FLEET_HUB_TLS", "yes")])
            )
            .await
            .unwrap_err()
            .contains("unhealthy"),
            "the flag's `off` must win over the env's garbage"
        );
    }

    /// Review w50-5: a hub switched back to `--local-host true` lists the
    /// row it hid itself; a row a person hid stays hidden.
    #[test]
    fn persist_unhides_a_local_row_it_hid_and_leaves_a_persons_hide() {
        let (_dir, store) = store_with_local_row();
        persist(&store, &resolved(false)).unwrap();
        assert!(
            store
                .lock()
                .unwrap()
                .get_host_row("local")
                .unwrap()
                .unwrap()
                .hidden
        );
        // Off twice: the second start must not forget who hid it.
        persist(&store, &resolved(false)).unwrap();
        persist(&store, &resolved(true)).unwrap();
        {
            let s = store.lock().unwrap();
            assert!(!s.get_host_row("local").unwrap().unwrap().hidden);
            // The person hides it: the next start leaves that alone.
            s.set_host_hidden("local", true).unwrap();
        }
        persist(&store, &resolved(true)).unwrap();
        assert!(
            store
                .lock()
                .unwrap()
                .get_host_row("local")
                .unwrap()
                .unwrap()
                .hidden
        );
    }

    #[test]
    fn persist_leaves_the_local_row_visible_when_it_is_a_fleet_host() {
        let (_dir, store) = store_with_local_row();
        let mut r = resolved(true);
        r.public_url = None;
        persist(&store, &r).unwrap();
        let s = store.lock().unwrap();
        assert_eq!(
            s.get_setting(SETTING_PUBLIC_URL).unwrap().as_deref(),
            Some("")
        );
        assert_eq!(
            s.get_setting(SETTING_LOCAL_HOST).unwrap().as_deref(),
            Some("true")
        );
        assert!(!s.get_host_row("local").unwrap().unwrap().hidden);
    }

    #[test]
    fn a_persisted_store_resolves_back_to_the_same_values() {
        let (_dir, store) = store_with_local_row();
        let mut r = resolved(false);
        r.bind = "127.0.0.1".parse().unwrap();
        r.allow_plaintext = true;
        persist(&store, &r).unwrap();
        let s = store.lock().unwrap();
        let settings = |k: &str| s.get_setting(k).ok().flatten();
        let opts = HubOptions {
            data_dir: Some("/unused".into()),
            ..HubOptions::default()
        };
        let back = resolve(&opts, &HashMap::new(), &settings).unwrap();
        assert_eq!(back, r);
    }

    // --- shutdown ordering (issue #144) --------------------------------
    //
    // `spawn_reconcile_tick`/`spawn_account_usage_tick` in fleet-core cover
    // the tick loop's own cancellation behaviour (a pass in flight finishes;
    // a pre-cancelled token starts none). What is specific to `serve` is the
    // ORDER: `ticks_cancel.cancel()` fires before `shutdown.cancel()` (so a
    // new pass cannot start during the drain, while an in-flight one keeps
    // its `/agent` websockets through the drain window), and ticks are
    // awaited, bounded, before `ssh.shutdown_all()`. Driving that through a
    // real `serve()` would need a live listener, a real SIGTERM and a real
    // reconcile pass against a fake host — much heavier scaffolding than the
    // ordering itself warrants. `await_ticks` is the piece that gives the
    // ordering its bound, so it is tested directly, with tokio's paused
    // clock so nothing here touches a real socket or a real sleep. The
    // relative order of the two `.cancel()` calls is pinned by this comment
    // and by review; see `serve`'s body.

    #[tokio::test(start_paused = true)]
    async fn await_ticks_returns_once_every_handle_finishes() {
        let h1 = tokio::spawn(async {});
        let h2 = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        });
        let started = tokio::time::Instant::now();
        await_ticks(vec![h1, h2], std::time::Duration::from_secs(5)).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "must not wait for the full timeout when both handles finish well within it"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn await_ticks_gives_up_after_the_bound_on_a_stuck_handle() {
        // A handle that never completes — the stand-in for a tick loop stuck
        // mid-pass — must not block shutdown past `timeout`.
        let notify = Arc::new(tokio::sync::Notify::new());
        let n2 = Arc::clone(&notify);
        let stuck = tokio::spawn(async move {
            n2.notified().await; // never notified: this task never finishes
        });
        let started = tokio::time::Instant::now();
        await_ticks(vec![stuck], std::time::Duration::from_millis(200)).await;
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(200),
            "must wait out the full bound before giving up on a stuck handle"
        );
    }
}
