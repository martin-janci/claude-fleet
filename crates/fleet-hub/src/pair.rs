//! `fleet-hub pair` and `fleet-hub client list|revoke`: the operator's side
//! of client access.
//!
//! All three drive the **running** hub rather than the database: a pairing
//! code only means something inside the process that will redeem it (the
//! registry is in memory), and revoking through the live server is what makes
//! the change visible on the very next request. So each command reads the
//! master token out of the data dir, resolves the port AND the TLS mode the
//! daemon runs with (flag > env > stored setting > default — the same
//! precedence `serve`/`init` resolve every `hub.*` value with), and then
//! calls the hub's own `/mcp` — `pair_client`, `list_clients`,
//! `revoke_client` — instead of opening a second write path into the store.
//!
//! The request is written by hand over a `tokio::net::TcpStream` — or, when
//! the hub terminates TLS itself (`--tls cert`), over the same client-side
//! TLS handshake `serve.rs`'s healthcheck probe uses
//! ([`crate::serve::maybe_tls`], [`crate::tls::insecure_probe_client`])
//! rather than a second TLS client: the only endpoint these commands ever
//! talk to is `127.0.0.1`, so an HTTP client crate would be a large
//! dependency for one loopback POST. The write-then-read-to-end is shared
//! too ([`crate::serve::write_and_read`]), parameterised by a
//! `tolerate_partial` flag so this module keeps its original strict
//! behaviour (any read error fails the call) while the healthcheck probe
//! keeps its own tolerance for bytes already read; the connect step (this
//! module's own [`NOT_RUNNING`] wording) and what each side does with the
//! bytes afterward stay separate from the healthcheck probe.

use crate::config::{resolve_data_dir, HubOptions, TlsMode};
use crate::out;
use crate::serve::{existing_db, maybe_tls};
use fleet_core::mcp::settings::McpSettings;
use fleet_core::service::hub::SETTING_TLS;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

/// Added to the hub's own per-tool deadline ([`fleet_core::mcp::tool_deadline`])
/// so the CLI never gives up before the hub does: `provision_hosts` and
/// `work_admin` run for minutes under the lifecycle cap, and a fixed short
/// limit reported a failure for a call the hub went on to finish. The same
/// margin the desktop's hub client adds (`src-tauri/src/backend/remote.rs`).
const CALL_MARGIN: Duration = Duration::from_secs(10);

/// How long [`call_tool`] waits for `tool`: the hub's deadline for it — which
/// already includes the confirmation window for a confirm-gated tool — plus
/// [`CALL_MARGIN`].
pub(crate) fn call_limit(tool: &str) -> Duration {
    fleet_core::mcp::tool_deadline(tool) + CALL_MARGIN
}

/// What a caller sees when nothing is listening. The hub must be RUNNING:
/// these commands do not (and must not) reach around it into state.db.
const NOT_RUNNING: &str = "start fleet-hub serve first";

/// Largest response read from the hub. `client list` on a big fleet is a few
/// kilobytes; this only bounds what a stray listener could make us buffer.
const MAX_RESPONSE: u64 = 1024 * 1024;

/// Where to reach the running hub, and with what.
pub(crate) struct HubConn {
    pub(crate) addr: SocketAddr,
    pub(crate) token: String,
    /// Whether the hub terminates TLS itself (`--tls cert`), resolved the
    /// same way `hub_conn` resolves `addr`'s port.
    pub(crate) tls: bool,
}

/// Read the master token out of the data dir and work out which port the
/// daemon is listening on. Never creates a data dir or a database: a token
/// minted into a fresh one is not this hub's.
///
/// The port follows the same precedence as everywhere else in this binary —
/// **flag > `FLEET_HUB_PORT` > the stored `mcp.port` > the default** — which
/// is what makes the `--port` that `docs/hub.md` documents for these three
/// commands actually work. Reading `mcp.port` alone looked right only because
/// the stored value usually IS the one `serve` runs with; it is not when the
/// daemon was started with a flag or an env value that was never persisted
/// (`healthcheck` resolves its port the same way, minus the store, which it
/// must not open).
///
/// The database is opened **read-only and unmigrated**
/// ([`Store::open_read_only`]). The daemon is running and holds this file; a
/// CLI built from a newer commit than the running `fleet-hub serve` would
/// otherwise apply its own migrations to the live database under the daemon,
/// and nothing here needs more than two `settings` rows.
pub(crate) fn hub_conn(
    opts: &HubOptions,
    env: &HashMap<String, String>,
) -> Result<HubConn, String> {
    let db = existing_db(&resolve_data_dir(opts, env))?;
    let store = fleet_core::store::Store::open_read_only(&db)
        .map_err(|e| format!("failed to read the hub database at {}: {e}", db.display()))?;
    let cfg = McpSettings::read(&store).map_err(|e| e.message)?;
    let token = cfg
        .token
        .ok_or("this hub has no master token yet; run fleet-hub init first")?;
    // `cfg.port` has already applied the default for a missing / unparseable
    // stored value, so it is the last resort here rather than a fourth level.
    let port = match crate::config::pick(
        "--port",
        opts.port.map(|p| p.to_string()),
        env,
        "FLEET_HUB_PORT",
        None,
    )? {
        Some(p) => crate::config::parse_port(&p)?,
        None => cfg.port,
    };
    // TLS: the same precedence `serve`/`init` resolve `hub.tls` with — flag >
    // `FLEET_HUB_TLS` > the stored setting > off. Unlike `healthcheck`, which
    // never opens `state.db` a second time while `serve` holds it for
    // writing, this command already opened it read-only above for the port
    // and the token, so the stored value costs nothing extra to read here.
    let tls = match crate::config::pick(
        "--tls",
        opts.tls.clone(),
        env,
        "FLEET_HUB_TLS",
        store
            .get_setting(SETTING_TLS)
            .map_err(|e| format!("read {SETTING_TLS}: {e}"))?,
    )? {
        Some(v) => TlsMode::parse(&v)?,
        None => TlsMode::default(),
    };
    if tls == TlsMode::Auto {
        return Err(crate::config::ACME_UNAVAILABLE.to_string());
    }
    let tls = tls.terminates_tls();
    // Loopback, like `healthcheck`: the CLI runs next to the daemon, and the
    // master token must not travel over anything but the loopback interface.
    Ok(HubConn {
        addr: SocketAddr::from(([127, 0, 0, 1], port)),
        token,
        tls,
    })
}

/// Call one MCP tool on the running hub and return its JSON result, within
/// the hub's own deadline for that tool plus a margin ([`call_limit`]).
pub(crate) async fn call_tool(
    conn: &HubConn,
    tool: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    call_tool_within(conn, tool, arguments, call_limit(tool)).await
}

/// [`call_tool`] with an explicit limit instead of [`call_limit`].
///
/// Giving up here does not stop the hub: the transport runs the tool in a
/// task of its own (stateless rmcp), so it finishes and records its outcome
/// after the CLI has stopped listening. The error says so rather than
/// reading as the call's failure.
pub(crate) async fn call_tool_within(
    conn: &HubConn,
    tool: &str,
    arguments: serde_json::Value,
    limit: Duration,
) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    })
    .to_string();
    let addr = conn.addr;
    // `Accept` carries both types because the transport answers SSE-framed;
    // rmcp refuses a request that does not accept `text/event-stream`.
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        conn.token,
        body.len()
    );
    let raw =
        match tokio::time::timeout(limit, exchange(addr, conn.tls, &request, MAX_RESPONSE)).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(format!(
                    "{addr} did not answer within {limit:.0?}; the hub may still be finishing \
                 the call — check its outcome before retrying"
                ))
            }
        };
    parse_tool_response(&raw)
}

/// Write `request` to `addr` and read the whole response back — over TLS
/// first when `tls`, reusing the healthcheck probe's own connect/handshake
/// code ([`maybe_tls`]) and its write-then-read-to-end
/// ([`crate::serve::write_and_read`]) rather than a second copy of either.
/// This connect step keeps its own error wording: [`NOT_RUNNING`] is what an
/// operator sees when nothing is listening, which the probe's connect (never
/// pointed at a hub the operator started themselves) has no need to say.
///
/// `tolerate_partial: false` — unlike the probe, this call wants the plain
/// network error when the read itself fails, even if some bytes already
/// arrived: a truncated response would otherwise surface as a confusing
/// downstream JSON-RPC parse failure instead of naming the reset.
///
/// `cap` bounds the read: this module's own calls pass its [`MAX_RESPONSE`]
/// (1 MiB, plenty for a `client list` or a pairing reply), but a caller with
/// a larger worst-case body — `reports.rs`'s `GET /reports` page — passes
/// its own.
pub(crate) async fn exchange(
    addr: SocketAddr,
    tls: bool,
    request: &str,
    cap: u64,
) -> Result<String, String> {
    let tcp = tokio::net::TcpStream::connect(addr).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::ConnectionRefused {
            format!("no hub is answering on {addr} — {NOT_RUNNING}")
        } else {
            format!("connect {addr}: {e}")
        }
    })?;
    let conn = maybe_tls(tcp, addr, tls).await?;
    let raw = crate::serve::write_and_read(conn, addr, request, cap, false).await?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// The tool result inside an HTTP response from the hub's `/mcp`.
///
/// The transport keeps SSE framing (that is what carries the keep-alive on
/// long polls), so the JSON-RPC envelope arrives on a `data:` line rather
/// than as the body; a plain JSON body is accepted too. A tool that failed
/// answers with `isError: true` and its `E_*` text — that becomes the CLI's
/// error, so the operator sees the hub's own words.
pub fn parse_tool_response(raw: &str) -> Result<serde_json::Value, String> {
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .ok_or("the hub sent a malformed HTTP response")?;
    let status = head.lines().next().unwrap_or_default().trim_end();
    // The status token, not a substring: a `contains(" 200")` matched the
    // reason phrase and any header that happened to carry " 200" too.
    let status_code = status.split_whitespace().nth(1);
    if status_code != Some("200") {
        return Err(match status_code {
            Some("401") | Some("403") => format!(
                "the hub refused this token ({status}); the master token in the data dir is not \
                 the one the running hub started with — restart it, or run fleet-hub token show"
            ),
            _ => format!("the hub answered {status}"),
        });
    }
    let payload = fleet_core::mcp::wire::last_event_payload(body);
    let envelope: serde_json::Value =
        serde_json::from_str(&payload).map_err(|e| format!("the hub sent unreadable JSON: {e}"))?;
    if let Some(err) = envelope.get("error") {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        return Err(format!("the hub refused the call: {msg}"));
    }
    let result = envelope
        .get("result")
        .ok_or("the hub's answer carried no result")?;
    let text = result
        .get("content")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("text"))
        .and_then(|t| t.as_str())
        .unwrap_or_default();
    if result.get("isError").and_then(|e| e.as_bool()) == Some(true) {
        return Err(text.to_string());
    }
    serde_json::from_str(text).map_err(|e| format!("the tool's result was not JSON: {e}"))
}

// The SSE de-chunking this used to carry now lives in
// `fleet_core::mcp::wire::last_event_payload`: the desktop's hub-client
// backend has to undo the same framing, and a second copy of a subtle parser
// is how the two drift apart. The tests below still exercise it through
// `parse_tool_response`.

// --- rendering ---------------------------------------------------------------

/// Render `url` as a QR code of Unicode half-blocks — two QR rows per text
/// row, so a code that needs 33 modules still fits an 80-column terminal.
pub fn render_qr(url: &str) -> Result<String, String> {
    use qrcode::render::unicode;
    let code = qrcode::QrCode::new(url.as_bytes())
        .map_err(|e| format!("could not encode the pairing URL as a QR code: {e}"))?;
    Ok(code
        .render::<unicode::Dense1x2>()
        .quiet_zone(true)
        .module_dimensions(1, 1)
        .build())
}

/// `YYYY-MM-DD HH:MM` (UTC) of a unix timestamp, or `-` for `None`.
pub fn fmt_time(ts: Option<i64>) -> String {
    let Some(ts) = ts else {
        return "-".to_string();
    };
    let day = fleet_core::service::usage::day_string(ts.div_euclid(86_400));
    let secs = ts.rem_euclid(86_400);
    format!("{day} {:02}:{:02}Z", secs / 3600, (secs % 3600) / 60)
}

/// Terminal columns `s` occupies, so a table of names in any script lines up.
///
/// `chars().count()` is wrong twice over for a client name — a phone is
/// commonly named in the owner's own script, and emoji are ordinary in a
/// device name: a CJK ideograph or an emoji takes two columns, and a
/// combining mark or a zero-width joiner takes none. A full
/// `unicode-width` table is not worth a dependency here (the only consumer is
/// one CLI table), so this covers the ranges a name realistically lands in
/// and falls back to one column, which is what every terminal assumes.
pub(crate) fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

fn char_width(c: char) -> usize {
    let cp = c as u32;
    let zero_width = matches!(cp,
        0x0300..=0x036F      // combining diacritics
        | 0x200B..=0x200F    // zero-width space … RTL mark
        | 0xFE00..=0xFE0F    // variation selectors (the emoji presentation one)
        | 0x1AB0..=0x1AFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F // more combining marks
    ) || c == '\u{2060}';
    if zero_width {
        return 0;
    }
    let wide = matches!(cp,
        0x1100..=0x115F      // Hangul Jamo
        | 0x2E80..=0x303E    // CJK radicals, Kangxi, CJK symbols
        | 0x3041..=0x33FF    // kana, Hangul compatibility jamo, CJK compat
        | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA000..=0xA4CF // CJK, Yi
        | 0xAC00..=0xD7A3    // Hangul syllables
        | 0xF900..=0xFAFF | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 // fullwidth forms
        | 0x1F300..=0x1F9FF  // emoji (symbols, pictographs, faces, supplemental)
        | 0x20000..=0x3FFFD  // CJK extensions B…
    );
    if wide {
        2
    } else {
        1
    }
}

/// The `client list` table: a header plus one line per row.
pub fn client_table(rows: &[serde_json::Value]) -> String {
    if rows.is_empty() {
        return "no paired clients".to_string();
    }
    let field = |r: &serde_json::Value, k: &str| {
        r.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let time = |r: &serde_json::Value, k: &str| fmt_time(r.get(k).and_then(|v| v.as_i64()));
    // The org a client is bound to (work graph M14.1b), a dash when unbound.
    let org = |r: &serde_json::Value| {
        r.get("org_id")
            .and_then(|v| v.as_i64())
            .map_or_else(|| "-".to_string(), |o| format!("org {o}"))
    };
    // Whose device it is (multi-user M1). A dash means nobody — a row the
    // migration's backfill did not reach, or one `client unbind-person` cut
    // loose — and such a device sees no private session at all.
    let person = |r: &serde_json::Value| {
        r.get("person_id")
            .and_then(|v| v.as_i64())
            .map_or_else(|| "-".to_string(), |p| format!("person {p}"))
    };
    // The person's effective role, not the per-device mirror column; a row
    // from an older hub has no such key and reads as `no`.
    let yes_no = |r: &serde_json::Value, k: &str| {
        if r.get(k).and_then(|v| v.as_bool()).unwrap_or(false) {
            "yes".to_string()
        } else {
            "no".to_string()
        }
    };
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            vec![
                field(r, "name"),
                field(r, "mode"),
                person(r),
                org(r),
                yes_no(r, "trusted"),
                yes_no(r, "assets_admin"),
                time(r, "created_at"),
                time(r, "last_seen_at"),
                time(r, "revoked_at"),
            ]
        })
        .collect();
    table(
        &[
            "NAME",
            "MODE",
            "PERSON",
            "ORG",
            "TRUSTED",
            "ASSETS",
            "CREATED",
            "LAST SEEN",
            "REVOKED",
        ],
        &cells,
    )
}

/// A header plus one line per row, columns padded to the widest cell.
///
/// The one table layout this CLI has: `client list` and `person list`
/// (multi-user M1) both render through it, so a second copy cannot drift
/// from this one on the two things that are easy to get wrong below.
pub(crate) fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut width: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in rows {
        for (w, c) in width.iter_mut().zip(row) {
            *w = (*w).max(display_width(c));
        }
    }
    // The last column is not padded, so a line never ends in trailing blanks.
    // Padding is counted in terminal columns, not `char`s: `{:<w$}` pads to a
    // char count, which would under-pad a CJK or emoji name (two columns per
    // char) and misalign every column after it.
    let line = |row: &[String]| {
        let mut s = String::new();
        for (i, (cell, w)) in row.iter().zip(&width).enumerate() {
            s.push_str(cell);
            if i + 1 == row.len() {
                break;
            }
            s.push_str(&" ".repeat(w.saturating_sub(display_width(cell))));
            s.push_str("  ");
        }
        s
    };
    let head: Vec<String> = header.iter().map(|h| (*h).to_string()).collect();
    std::iter::once(line(&head))
        .chain(rows.iter().map(|r| line(r)))
        .collect::<Vec<_>>()
        .join("\n")
}

// --- the commands ------------------------------------------------------------

/// `fleet-hub pair --name <name> [--mode …] [--ttl …] [--trusted] [--org
/// <id>] [--person <name>]`: mint a code through the running hub and show
/// the URL as a QR for a phone camera. `--org` binds the client to one org
/// from its first request (work graph M14.1b); `--person` says whose device
/// it is (multi-user M1), and left out, the HUB defaults it to its own owner
/// — this side never guesses a name.
#[allow(clippy::too_many_arguments)]
pub async fn pair(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    name: &str,
    mode: Option<&str>,
    ttl: Option<u64>,
    trusted: bool,
    org: Option<i64>,
    person: Option<&str>,
) -> Result<ExitCode, String> {
    let conn = hub_conn(opts, env)?;
    let mut args = serde_json::json!({ "name": name, "trusted": trusted });
    if let Some(o) = org {
        args["org_id"] = serde_json::Value::from(o);
    }
    // Left out entirely when the operator named nobody, so the HUB applies
    // the default (its own owner): the CLI must not guess a name here, or a
    // renamed owner would pair a second person under the old one.
    if let Some(p) = person {
        args["person"] = serde_json::Value::String(p.to_string());
    }
    if let Some(m) = mode {
        args["mode"] = serde_json::Value::String(m.to_string());
    }
    if let Some(t) = ttl {
        args["ttl_s"] = serde_json::Value::from(t);
    }
    let v = call_tool(&conn, "pair_client", args).await?;
    let url = v["url"].as_str().unwrap_or_default();
    // A peer or updater code is not redeemed by the app (w76-6): no QR, and
    // the next step names the command that takes it.
    let by_app = !matches!(mode, Some("peer") | Some("updater"));
    if by_app {
        out::line(&render_qr(url)?);
    }
    out::line(url);
    out::line("");
    out::line(&format!(
        "client:  {} ({}{})",
        v["name"].as_str().unwrap_or(name),
        v["mode"].as_str().unwrap_or("full"),
        if v["trusted"].as_bool().unwrap_or(false) {
            ", trusted — its prompts reach agents unmarked"
        } else {
            ""
        }
    ));
    if let Some(p) = v["person"].as_str() {
        out::line(&format!(
            "person:  {p} — the sessions it starts are private to them, and it \
             sees no session of anybody else's unless that person shares one"
        ));
    }
    if let Some(o) = v["org_id"].as_i64() {
        out::line(&format!(
            "org:     {o} — it reads only that org's work and sessions (and unassigned ones \
             while the org's bound_sees_unassigned is on)"
        ));
    }
    out::line(&format!(
        "expires: in {} s — the code works once, and a hub restart voids it",
        v["expires_in_s"].as_u64().unwrap_or(0)
    ));
    out::line(&next_step(mode, url));
    Ok(ExitCode::SUCCESS)
}

/// What to do with a pairing `url` minted for `mode`.
fn next_step(mode: Option<&str>, url: &str) -> String {
    match mode {
        Some("peer") => {
            let (base, code) = url
                .split_once("/pair#")
                .unwrap_or((url, "<the code after # above>"));
            format!("On the other hub: fleet-hub peer add {base} {code}")
        }
        Some("updater") => format!("On this machine: sudo fleet-hub update pair '{url}'"),
        _ => "Scan it with the claude-fleet app on the device you are pairing.".into(),
    }
}

/// `fleet-hub client list [--include-revoked]`.
pub async fn client_list(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    include_revoked: bool,
) -> Result<ExitCode, String> {
    let conn = hub_conn(opts, env)?;
    let v = call_tool(
        &conn,
        "list_clients",
        serde_json::json!({ "include_revoked": include_revoked }),
    )
    .await?;
    let rows = v.as_array().cloned().unwrap_or_default();
    out::line(&client_table(&rows));
    Ok(ExitCode::SUCCESS)
}

/// `fleet-hub client trust <name>` / `client untrust <name>`.
pub async fn client_trust(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    name: &str,
    trusted: bool,
) -> Result<ExitCode, String> {
    let conn = hub_conn(opts, env)?;
    let v = call_tool(
        &conn,
        "set_client_trust",
        serde_json::json!({ "name": name, "trusted": trusted }),
    )
    .await?;
    let shown = v["name"].as_str().unwrap_or(name);
    out::line(&if trusted {
        format!(
            "trusted {shown}'s person (since {}); the prompts of every full device of theirs \
             reach agents unmarked from its next call on",
            fmt_time(v["trusted_at"].as_i64())
        )
    } else {
        format!(
            "untrusted {shown}'s person; the prompts of their devices are marked again from \
             the next call on"
        )
    });
    Ok(ExitCode::SUCCESS)
}

/// `fleet-hub client grant <name> assets [--catalog NAME]` / `client ungrant
/// <name> assets [--catalog NAME]`: let a paired client manage an asset
/// catalog (the personal one by default) through `catalog_admin`, or take
/// that back (R12). Written straight to `state.db`, like `host-token-mode`: the
/// hub reads the grant live on every `catalog_admin` call, so a running hub
/// honours it from the client's next call and no running hub is needed.
pub fn client_grant(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    name: &str,
    grant: crate::Grant,
    catalog: Option<&str>,
    on: bool,
) -> Result<ExitCode, String> {
    crate::serve::existing_db(&crate::config::resolve_data_dir(opts, env))?;
    let store = crate::serve::open_store(opts, env)?;
    let crate::Grant::Assets = grant;
    match catalog.filter(|c| *c != fleet_core::service::catalog::catalogs::PERSONAL) {
        None => {
            let row = store
                .set_client_assets_admin(name, on)
                .map_err(|e| e.message)?;
            crate::person::record(
                &store,
                "grant_catalog",
                "device",
                &row.name,
                serde_json::json!({ "device": row.name, "catalog": "personal", "on": on }),
            );
            out::line(&if on {
                format!(
                    "{} may manage the asset catalog (since {}): editing assets, Sync and Secrets \
                     from its Assets tab, on this hub's checkout and hosts",
                    row.name,
                    fmt_time(row.assets_admin_at)
                )
            } else {
                format!(
                    "{} no longer manages the asset catalog; its Assets tab is read-only from its next call",
                    row.name
                )
            });
        }
        Some(cat) => {
            let id = store
                .get_catalog_by_name(cat)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no catalog named {cat}; see `fleet-hub catalog list`"))?
                .id;
            let row = store
                .set_client_catalog_grant(name, id, on)
                .map_err(|e| e.message)?;
            crate::person::record(
                &store,
                "grant_catalog",
                "device",
                &row.name,
                serde_json::json!({ "device": row.name, "catalog": cat, "on": on }),
            );
            out::line(&if on {
                format!("{} may manage catalog {cat} from its next call", row.name)
            } else {
                format!("{} no longer manages catalog {cat}", row.name)
            });
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `fleet-hub client bind-person <name> <person>` / `client unbind-person
/// <name>` (multi-user M1): hand a paired device to a person, or take it
/// back.
///
/// Written straight to `state.db` like [`client_grant`], and deliberately
/// NOT through `work_admin { assign_client }` the way [`client_bind`] does
/// its org: `work_admin` is the org graph's tool, each of its actions is
/// enumerated by the isolation matrix, and whose DEVICE this is is not an
/// org-graph question. The auth-epoch trigger of migration 098 fires on the
/// write, so a running hub resolves the device to its new person on its very
/// next request and its open `/events` stream ends at the next beat
/// (`mcp::events_route::client_is_live`) instead of reading on under the old
/// binding — which is why no running hub is needed here.
///
/// The person is created when this hub has never heard of the name, the same
/// "name it and it exists" the pairing path uses: handing a laptop to a new
/// colleague is one command, not two.
///
/// Which is why the TARGET DEVICE is checked first. `create_person` is a
/// write, and the two things that refuse a bind outright are about the
/// DEVICE — an unknown name, or a `peer` / `updater` row, which is nobody's
/// device. Creating the person before those checks left a `people` row behind
/// for good on every such refusal, and the operator's retry then hit the
/// live-name unique index. `Store::set_client_person` is still the gate that
/// refuses both (it re-reads the row itself, and names the row it wrote);
/// this read only decides whether a person is worth creating at all.
pub fn client_bind_person(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    name: &str,
    person: Option<&str>,
) -> Result<ExitCode, String> {
    crate::serve::existing_db(&crate::config::resolve_data_dir(opts, env))?;
    let store = crate::serve::open_store(opts, env)?;
    // Names are stored trimmed (`store::validate_client_name`), and
    // `set_client_person` trims what it is asked to bind; match it here so
    // this pre-check cannot disagree with the write about which row is meant.
    let wanted = name.trim();
    let device = store
        .active_client_tokens()
        .map_err(|e| e.message)?
        .into_iter()
        .find(|c| c.name == wanted)
        .ok_or_else(|| format!("no active client token named '{wanted}'"))?;
    if let Some(what) = fleet_core::store::machine_token_kind(&device.mode) {
        return Err(format!(
            "'{}' is {what}; it is not a person's device",
            device.name
        ));
    }
    let target = match person {
        Some(p) => {
            let p = fleet_core::store::validate_person_name(p).map_err(|e| e.message)?;
            Some(match store.get_person_by_name(&p).map_err(|e| e.message)? {
                Some(existing) => existing,
                None => {
                    let created = store.create_person(&p, None).map_err(|e| e.message)?;
                    crate::person::record(
                        &store,
                        "provision",
                        "person",
                        &created.id.to_string(),
                        serde_json::json!({ "name": created.name, "via": "bind-person" }),
                    );
                    created
                }
            })
        }
        None => None,
    };
    let row = store
        .set_client_person(name, target.as_ref().map(|p| p.id))
        .map_err(|e| e.message)?;
    crate::person::record(
        &store,
        "set_device_person",
        "device",
        &row.name,
        serde_json::json!({ "device": row.name, "person_id": row.person_id }),
    );
    out::line(&match &target {
        Some(p) => format!(
            "{} is {}'s device from its next request: it sees their sessions and the ones \
             they have been shared, and no others",
            row.name, p.name
        ),
        None => format!(
            "{} belongs to nobody from its next request: it sees no private session at all. \
             It is still paired — client revoke is what ends that",
            row.name
        ),
    });
    Ok(ExitCode::SUCCESS)
}

/// `fleet-hub client bind <name> <org>` / `client unbind <name>` (work graph
/// M14): bind a paired client to one org, or lift the binding. Its streams
/// end at their next beat and it reconnects under the new scope.
pub async fn client_bind(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    name: &str,
    org: Option<i64>,
) -> Result<ExitCode, String> {
    let conn = hub_conn(opts, env)?;
    let mut args = serde_json::json!({ "action": "assign_client", "name": name });
    if let Some(o) = org {
        args["org_id"] = serde_json::Value::from(o);
    }
    let v = call_tool(&conn, "work_admin", args).await?;
    let shown = v["name"].as_str().unwrap_or(name);
    out::line(&match v["org_id"].as_i64() {
        Some(o) => format!(
            "bound {shown} to org {o}: from its next request it reads only that org's work \
             and sessions (and unassigned ones while the org's bound_sees_unassigned is on)"
        ),
        None => format!("unbound {shown}: it reads every org again"),
    });
    Ok(ExitCode::SUCCESS)
}

/// `fleet-hub client revoke <name>`.
pub async fn client_revoke(
    opts: &HubOptions,
    env: &HashMap<String, String>,
    name: &str,
) -> Result<ExitCode, String> {
    let conn = hub_conn(opts, env)?;
    let v = call_tool(&conn, "revoke_client", serde_json::json!({ "name": name })).await?;
    out::line(&format!(
        "revoked {} (paired {}); its next request is refused and the name is free again",
        v["name"].as_str().unwrap_or(name),
        fmt_time(v["created_at"].as_i64())
    ));
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    /// w76-6: a peer or updater code names the command that takes it.
    #[test]
    fn a_peer_or_updater_code_names_its_next_step() {
        assert_eq!(
            super::next_step(Some("peer"), "https://hub.example/pair#ABCDEFGH"),
            "On the other hub: fleet-hub peer add https://hub.example ABCDEFGH"
        );
        assert!(super::next_step(Some("updater"), "https://h/pair#X")
            .contains("sudo fleet-hub update pair 'https://h/pair#X'"));
        assert!(super::next_step(None, "u").contains("claude-fleet app"));
    }

    use super::*;

    /// A data dir holding a migrated `state.db` with a master token and a
    /// stored `mcp.port`, the way `fleet-hub init` leaves one. The `TempDir`
    /// is returned because it must outlive the calls that read it.
    fn data_dir_with_port(stored: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let store = fleet_core::store::Store::open_with_bus(
            &dir.path().join("state.db"),
            std::sync::Arc::new(fleet_core::events::NoopEventBus),
        )
        .unwrap();
        store
            .set_setting(fleet_core::mcp::SETTING_TOKEN, &"a".repeat(64))
            .unwrap();
        store
            .set_setting(fleet_core::mcp::SETTING_PORT, stored)
            .unwrap();
        dir
    }

    fn opts_for(dir: &tempfile::TempDir, port: Option<u16>) -> HubOptions {
        HubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            port,
            ..Default::default()
        }
    }

    /// `docs/hub.md` tells the operator to point `pair` / `client list` /
    /// `client revoke` at "the same data dir and port it runs with
    /// (`--data-dir`, `--port`, or the `FLEET_HUB_*` env)". So the port is
    /// resolved the way `healthcheck` resolves it — flag > env > the stored
    /// `mcp.port` > default — and not read out of the store alone, which
    /// worked only while the stored value happened to be the right one.
    #[test]
    fn the_port_flag_and_env_beat_the_stored_setting() {
        let dir = data_dir_with_port("4180");
        let no_env = HashMap::new();

        // Nothing given: the stored value, as before.
        let conn = hub_conn(&opts_for(&dir, None), &no_env).expect("stored port");
        assert_eq!(conn.addr.port(), 4180);
        assert_eq!(conn.addr.ip(), std::net::IpAddr::from([127, 0, 0, 1]));

        // The flag wins over a DIFFERENT stored value.
        let conn = hub_conn(&opts_for(&dir, Some(4999)), &no_env).expect("--port");
        assert_eq!(conn.addr.port(), 4999, "--port must beat the stored 4180");

        // The env wins over the store, and the flag over the env.
        let env: HashMap<String, String> =
            [("FLEET_HUB_PORT".to_string(), "4998".to_string())].into();
        assert_eq!(
            hub_conn(&opts_for(&dir, None), &env)
                .expect("env")
                .addr
                .port(),
            4998
        );
        assert_eq!(
            hub_conn(&opts_for(&dir, Some(4999)), &env)
                .expect("--port over env")
                .addr
                .port(),
            4999
        );

        // An unparseable env value is an error, not a silent fallback.
        let bad: HashMap<String, String> =
            [("FLEET_HUB_PORT".to_string(), "not-a-port".to_string())].into();
        // (`expect_err` would need `Debug` on `HubConn`, which carries the
        // master token — it deliberately has none.)
        let e = match hub_conn(&opts_for(&dir, None), &bad) {
            Err(e) => e,
            Ok(_) => panic!("an unparseable FLEET_HUB_PORT must be refused"),
        };
        assert!(e.contains("not-a-port"), "{e}");
    }

    /// `hub.tls` resolves the same way `mcp.port` does: flag > env > the
    /// stored setting > off — the precedence `serve`/`init` use for every
    /// `hub.*` value. This is deliberately NOT `healthcheck`'s flag > env >
    /// default, which never reads the store at all because it must not open
    /// `state.db` a second time while `serve` holds it for writing; this
    /// command already opens the store read-only above for the port and the
    /// token, so reading `hub.tls` the same way costs nothing extra.
    #[test]
    fn the_tls_flag_and_env_beat_the_stored_setting() {
        let dir = data_dir_with_port("4180");
        {
            let store = fleet_core::store::Store::open_with_bus(
                &dir.path().join("state.db"),
                std::sync::Arc::new(fleet_core::events::NoopEventBus),
            )
            .unwrap();
            store.set_setting(SETTING_TLS, "cert").unwrap();
        }
        let no_env = HashMap::new();

        // Nothing given: the stored `cert` mode is picked up.
        let conn = hub_conn(&opts_for(&dir, None), &no_env).expect("stored tls");
        assert!(conn.tls, "hub.tls=cert in the store must be picked up");

        // The flag wins over the stored value.
        let mut opts = opts_for(&dir, None);
        opts.tls = Some("off".to_string());
        let conn = hub_conn(&opts, &no_env).expect("--tls off");
        assert!(!conn.tls, "--tls off must beat the stored cert");

        // The env wins over the store.
        let env: HashMap<String, String> =
            [("FLEET_HUB_TLS".to_string(), "off".to_string())].into();
        assert!(!hub_conn(&opts_for(&dir, None), &env).unwrap().tls);

        // A bad value is refused, naming the flag.
        let mut opts = opts_for(&dir, None);
        opts.tls = Some("yes".to_string());
        let e = match hub_conn(&opts, &no_env) {
            Err(e) => e,
            Ok(_) => panic!("--tls yes must be refused"),
        };
        assert!(e.contains("--tls"), "{e}");
    }

    /// `hub.tls=auto` is refused here the same way `config::resolve` refuses
    /// it for `serve`/`init` — `terminates_tls()` is true for both `Auto` and
    /// `Cert`, so without this check `pair`/`client` would silently speak a
    /// client-side TLS handshake `serve` never offered, against a hub that is
    /// actually plaintext.
    #[test]
    fn tls_auto_is_refused_like_resolve_refuses_it() {
        let dir = data_dir_with_port("4180");
        let mut opts = opts_for(&dir, None);
        opts.tls = Some("auto".to_string());
        let no_env = HashMap::new();
        let e = match hub_conn(&opts, &no_env) {
            Err(e) => e,
            Ok(_) => panic!("--tls auto must be refused, not silently treated as cert"),
        };
        assert_eq!(e, crate::config::ACME_UNAVAILABLE);
    }

    /// One `tools/call` answer as the hub really frames it: SSE, so the JSON
    /// is on a `data:` line rather than being the whole body.
    fn sse(payload: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
             event: message\r\ndata: {payload}\r\n\r\n"
        )
    }

    #[test]
    fn a_tool_result_is_read_out_of_the_sse_frame() {
        let inner = r#"{\"url\":\"http://127.0.0.1:4180/pair#ABCD1234\",\"code\":\"ABCD1234\"}"#;
        let raw = sse(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"content":[{{"type":"text","text":"{inner}"}}]}}}}"#
        ));
        let v = parse_tool_response(&raw).expect("a result");
        assert_eq!(v["code"], "ABCD1234");
        assert_eq!(v["url"], "http://127.0.0.1:4180/pair#ABCD1234");
    }

    #[test]
    fn a_plain_json_body_is_read_too() {
        // `json_response` is off today, but a hub that switched it on must not
        // make the CLI unusable.
        let raw = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n\
                   {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\
                   \"text\":\"[]\"}]}}";
        assert_eq!(parse_tool_response(raw).unwrap(), serde_json::json!([]));
    }

    #[test]
    fn a_tool_error_becomes_the_cli_error() {
        let raw = sse(
            r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"E_EXISTS: a live client named 'phone' already exists"}]}}"#,
        );
        let e = parse_tool_response(&raw).expect_err("an error");
        assert!(e.contains("E_EXISTS"), "{e}");
        assert!(e.contains("phone"), "{e}");
    }

    #[test]
    fn a_jsonrpc_error_and_a_bad_status_are_reported_as_such() {
        let raw =
            sse(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"tool not found"}}"#);
        assert!(parse_tool_response(&raw)
            .expect_err("an error")
            .contains("tool not found"));
        // A 401 is the one the operator will actually hit: a stale token.
        let unauth = "HTTP/1.1 401 Unauthorized\r\nconnection: close\r\n\r\n";
        let e = parse_tool_response(unauth).expect_err("401");
        assert!(e.contains("401"), "{e}");
        assert!(
            e.to_lowercase().contains("token"),
            "a 401 must point at the token: {e}"
        );
        // Nothing parseable at all is an error, not a panic.
        assert!(parse_tool_response("").is_err());
        assert!(parse_tool_response("HTTP/1.1 200 OK\r\n\r\nnot json").is_err());
    }

    /// The transport frames one JSON-RPC answer per response today, but SSE
    /// allows a keep-alive comment or a second frame ahead of it, and allows
    /// one event's payload to span several `data:` lines (joined with `\n`).
    /// The old "last `data:` line wins" read both cases wrongly — silently.
    #[test]
    fn several_sse_frames_and_multi_line_data_are_de_chunked() {
        let result = |text: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"content":[{{"type":"text","text":"{text}"}}]}}}}"#
            )
        };
        // A keep-alive comment and an earlier frame before the answer.
        let raw = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
             : ping\n\nevent: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
            result(r#"[]"#),
            result(r#"{\"code\":\"LATER\"}"#)
        );
        assert_eq!(
            parse_tool_response(&raw).expect("a result")["code"],
            "LATER"
        );

        // One event whose payload is split over several `data:` lines: the
        // spec joins them with a newline, which JSON tolerates inside the
        // envelope. Taking only the last line used to yield unparseable JSON.
        let envelope = result(r#"{\"code\":\"SPLIT\"}"#);
        let (head, tail) = envelope.split_at(envelope.len() / 2);
        let raw = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
             event: message\ndata: {head}\ndata: {tail}\n\n"
        );
        let v = parse_tool_response(&raw).expect("a re-assembled result");
        assert_eq!(v["code"], "SPLIT");
    }

    /// The status line is read as a token. `contains(" 200")` also matched a
    /// reason phrase or a header that happened to carry " 200".
    #[test]
    fn only_a_200_status_token_counts_as_success() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"[]"}]}}"#;
        let raw = format!("HTTP/1.1 500 Internal Error 200 OK\r\n\r\n{body}");
        let e = parse_tool_response(&raw).expect_err("a 500 is not a success");
        assert!(e.contains("500"), "{e}");
        // And a real 200 still parses.
        let ok = format!("HTTP/1.1 200 OK\r\n\r\n{body}");
        assert_eq!(parse_tool_response(&ok).unwrap(), serde_json::json!([]));
    }

    #[test]
    fn the_qr_renders_as_half_blocks_and_stays_terminal_sized() {
        let url = "http://127.0.0.1:4180/pair#ABCD1234";
        let qr = render_qr(url).expect("a QR");
        let lines: Vec<&str> = qr.lines().collect();
        assert!(lines.len() > 8, "a QR has rows: {}", lines.len());
        // Dense1x2 draws with half-block characters and a quiet zone.
        assert!(
            qr.chars().any(|c| matches!(c, '█' | '▀' | '▄')),
            "expected half-blocks:\n{qr}"
        );
        // It has to fit a terminal next to the URL printed under it.
        let widest = lines.iter().map(|l| l.chars().count()).max().unwrap();
        assert!(widest <= 80, "QR is {widest} columns wide");
        // Same input, same picture.
        assert_eq!(render_qr(url).unwrap(), qr);
    }

    #[test]
    fn times_render_as_utc_minutes_or_a_dash() {
        assert_eq!(fmt_time(Some(1_700_000_000)), "2023-11-14 22:13Z");
        assert_eq!(fmt_time(Some(0)), "1970-01-01 00:00Z");
        assert_eq!(fmt_time(None), "-");
    }

    #[test]
    fn the_client_table_shows_every_column_and_never_a_digest() {
        let rows = vec![
            serde_json::json!({
                "id": 2, "name": "phone", "mode": "full",
                "created_at": 1_700_000_000, "last_seen_at": 1_700_000_600,
                "revoked_at": serde_json::Value::Null,
                "trusted_at": 1_700_000_300, "trusted": true,
                "assets_admin": false, "person_id": 1
            }),
            serde_json::json!({
                "id": 1, "name": "old kiosk", "mode": "readonly",
                "created_at": 1_600_000_000, "last_seen_at": serde_json::Value::Null,
                "revoked_at": 1_600_000_900
            }),
        ];
        let t = client_table(&rows);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 3, "a header and two rows:\n{t}");
        assert!(
            lines[0].contains("NAME") && lines[0].contains("MODE"),
            "{t}"
        );
        assert!(
            lines[0].contains("CREATED") && lines[0].contains("LAST SEEN"),
            "{t}"
        );
        assert!(
            lines[0].contains("REVOKED") && lines[0].contains("TRUSTED"),
            "{t}"
        );
        assert!(lines[0].contains("ASSETS"), "{t}");
        // Multi-user M1: whose device each row is.
        assert!(lines[0].contains("PERSON"), "{t}");
        assert!(
            lines[1].contains("phone") && lines[1].contains("full"),
            "{t}"
        );
        assert!(lines[1].contains("2023-11-14 22:13Z"), "{t}");
        // TRUSTED and ASSETS are the person's effective role, yes or no (no
        // for a row from a hub that predates the columns); the per-device
        // `trusted_at` mirror is not shown.
        assert!(!t.contains("2023-11-14 22:18Z"), "{t}");
        assert!(
            lines[1].contains(" yes ") && lines[1].contains(" no "),
            "{t}"
        );
        assert!(!lines[2].contains("yes"), "{t}");
        // PERSON is the person id for a bound device; a row from a hub that
        // predates the column reads as a dash, counted above.
        assert!(lines[1].contains("person 1"), "{t}");
        assert_eq!(
            lines[2].split_whitespace().filter(|c| *c == "-").count(),
            3,
            "a dash for PERSON, ORG and LAST SEEN:\n{t}"
        );
        // A live client's revoked column is a dash, not an empty gap.
        assert!(lines[1].trim_end().ends_with('-'), "{t}");
        assert!(
            lines[2].contains("old kiosk") && lines[2].contains("readonly"),
            "{t}"
        );
        // The one thing that must never be printed.
        assert!(!t.contains("token"), "{t}");
        // An empty fleet still says something.
        assert_eq!(client_table(&[]), "no paired clients");
    }

    /// A phone is commonly named in its owner's own script. Padding by
    /// `chars().count()` under-pads a CJK or emoji name — two terminal
    /// columns per character — and every column after it walks left.
    #[test]
    fn the_table_lines_up_for_wide_and_zero_width_names() {
        let row = |name: &str| {
            serde_json::json!({
                "id": 1, "name": name, "mode": "full",
                "created_at": 1_700_000_000,
                "last_seen_at": serde_json::Value::Null,
                "revoked_at": serde_json::Value::Null
            })
        };
        let t = client_table(&[row("马丁的手机"), row("phone"), row("e\u{301}mile 📱")]);
        let lines: Vec<&str> = t.lines().collect();
        // Every MODE cell starts in the same terminal column.
        let mode_col =
            |l: &str| display_width(&l[..l.find("full").or_else(|| l.find("MODE")).unwrap()]);
        let cols: Vec<usize> = lines.iter().map(|l| mode_col(l)).collect();
        assert!(
            cols.windows(2).all(|w| w[0] == w[1]),
            "MODE starts at columns {cols:?}:\n{t}"
        );

        // The width helper itself: wide is 2, combining and ZWJ are 0.
        assert_eq!(display_width("马丁"), 4);
        assert_eq!(display_width("phone"), 5);
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(display_width("📱"), 2);
        assert_eq!(display_width("👍\u{fe0f}"), 2);
    }

    /// A hub that accepts and then says nothing: the call gives up after
    /// the limit IT was given — not the fast admin default — and says the
    /// hub may still be working, since the hub never saw the CLI give up.
    #[tokio::test]
    async fn a_silent_hub_times_out_at_the_callers_limit_and_says_it_may_be_finishing() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            // Keep the socket open and never answer.
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(sock);
        });
        let conn = HubConn {
            addr,
            token: "t".repeat(64),
            tls: false,
        };
        let started = std::time::Instant::now();
        let err = call_tool_within(
            &conn,
            "work_admin",
            serde_json::json!({}),
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
        assert!(err.contains("did not answer within 200ms"), "{err}");
        assert!(err.contains("may still be finishing"), "{err}");
        hold.abort();
    }

    /// The CLI outwaits the hub's own deadline for every tool it calls:
    /// `provision_hosts` and `work_admin` are lifecycle calls (300 s), and
    /// `work_admin` / `merge_host` are confirm-gated, so the hub's deadline
    /// already includes the 600 s confirmation window.
    #[test]
    fn the_call_limit_outwaits_the_hubs_deadline() {
        assert_eq!(call_limit("provision_hosts"), Duration::from_secs(310));
        assert_eq!(call_limit("pair_client"), Duration::from_secs(70));
        assert_eq!(call_limit("merge_host"), Duration::from_secs(670));
        assert_eq!(call_limit("work_admin"), Duration::from_secs(910));
        // `tracker test` (work_admin) makes several provider requests, each
        // allowed the hub's own HTTPS timeout; the CLI must outwait them.
        let per_request = fleet_core::net::https::DEFAULT_TIMEOUT;
        assert!(call_limit("work_admin") >= per_request * 5);
        assert!(call_limit("work_admin") >= Duration::from_secs(120));
        for tool in [
            "provision_hosts",
            "pair_client",
            "work_admin",
            "revoke_client",
        ] {
            assert!(
                call_limit(tool) > fleet_core::mcp::tool_deadline(tool),
                "{tool}"
            );
        }
    }

    /// A minimal, real hub: a `state.db` with a master token, and a
    /// listener speaking the actual MCP transport, optionally behind the
    /// TLS acceptor `tls::acceptor` builds for `--tls cert`. Returns the
    /// `TempDir` (must outlive `pair`/`client_*` calls against it), the
    /// shutdown token and the serve task, which the caller must cancel and
    /// join.
    async fn running_hub(
        tls: Option<crate::tls::HubTls>,
    ) -> (
        tempfile::TempDir,
        tokio_util::sync::CancellationToken,
        tokio::task::JoinHandle<()>,
    ) {
        use fleet_core::events::NoopEventBus;
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();

        let token = "b".repeat(64);
        let store = fleet_core::store::Store::open_with_bus(
            &dir.path().join("state.db"),
            Arc::new(NoopEventBus),
        )
        .unwrap();
        store
            .set_setting(fleet_core::mcp::SETTING_TOKEN, &token)
            .unwrap();
        store
            .set_setting(fleet_core::mcp::SETTING_PORT, &port.to_string())
            .unwrap();
        store
            .set_setting(SETTING_TLS, if tls.is_some() { "cert" } else { "off" })
            .unwrap();

        let (shutdown, task) = fleet_core::mcp::start_with_listener(
            Arc::new(Mutex::new(store)),
            Arc::new(fleet_core::ssh::SshClient::new()),
            fleet_core::cancel::CancellationRegistry::new(),
            Arc::new(fleet_core::service::tunnel::TunnelSupervisor::new()),
            fleet_core::mcp::McpGuards::new(Arc::new(
                |_: &fleet_core::mcp::guard::ConfirmRequest| {},
            )),
            listener,
            token,
            vec![],
            None,
            // Read through a pool and authorize through the token cache, as
            // `serve` does: `pair` is the hub path that mints a client token.
            fleet_core::store::ReadPool::open(
                &dir.path().join("state.db"),
                fleet_core::store::READ_POOL_SIZE,
            )
            .unwrap()
            .map(Arc::new),
            tls,
        )
        .await
        .unwrap();
        (dir, shutdown, task)
    }

    /// The whole point of the task: `fleet-hub pair` against a hub running
    /// `--tls cert` — today's hand-rolled `TcpStream` cannot complete the
    /// handshake at all, so this fails without the fix.
    #[tokio::test]
    async fn pair_reaches_a_hub_that_terminates_tls() {
        let cert_dir = tempfile::tempdir().unwrap();
        let (cert, key, _) = crate::tls::tests::self_signed(cert_dir.path());
        let tls = crate::tls::acceptor(&crate::tls::tests::cert_resolved(cert, key))
            .unwrap()
            .expect("cert mode");

        let (dir, shutdown, task) = running_hub(Some(tls)).await;
        let opts = opts_for(&dir, None);
        // `person: None` — the hub defaults the device to its own owner, which is
        // what an operator typing no `--person` gets; these two tests are about
        // the transport, not about whose device it is.
        let result = pair(
            &opts,
            &HashMap::new(),
            "phone",
            None,
            None,
            false,
            None,
            None,
        )
        .await;
        shutdown.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        assert!(result.is_ok(), "pair over TLS must succeed: {result:?}");
    }

    /// The unchanged path: `fleet-hub pair` against a plaintext hub, which
    /// must keep working exactly as before.
    #[tokio::test]
    async fn pair_reaches_a_plaintext_hub() {
        let (dir, shutdown, task) = running_hub(None).await;
        let opts = opts_for(&dir, None);
        // `person: None` — the hub defaults the device to its own owner, which is
        // what an operator typing no `--person` gets; these two tests are about
        // the transport, not about whose device it is.
        let result = pair(
            &opts,
            &HashMap::new(),
            "phone",
            None,
            None,
            false,
            None,
            None,
        )
        .await;
        shutdown.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        assert!(
            result.is_ok(),
            "pair over plaintext must succeed: {result:?}"
        );
    }
    /// A REFUSED bind must leave nobody behind. `create_person` is a write,
    /// so running it before the target device was checked meant binding an
    /// unknown device name — or a `peer` / `updater` row, which is nobody's
    /// device — created the person and then failed, permanently: the
    /// operator's retry hit the live-name unique index and the orphan row
    /// stayed in `people` for good.
    #[test]
    fn a_refused_bind_person_creates_nobody() {
        let dir = data_dir_with_port("4180");
        let env = HashMap::new();
        let opts = opts_for(&dir, None);
        {
            let store = crate::serve::open_store(&opts, &env).expect("store");
            store
                .insert_client_token("hub-b", &"b".repeat(64), "peer")
                .expect("a peer link");
            store
                .insert_client_token("laptop", &"c".repeat(64), "full")
                .expect("a device");
        }
        for (device, person) in [("nobody", "ada"), ("hub-b", "bob")] {
            assert!(
                client_bind_person(&opts, &env, device, Some(person)).is_err(),
                "{device} must be refused"
            );
            let store = crate::serve::open_store(&opts, &env).expect("store");
            assert!(
                store.get_person_by_name(person).expect("read").is_none(),
                "the refused bind of {device} created {person}"
            );
        }
        // The healthy path still creates the person and binds the device.
        assert!(client_bind_person(&opts, &env, "laptop", Some("ada")).is_ok());
        let store = crate::serve::open_store(&opts, &env).expect("store");
        let ada = store.get_person_by_name("ada").expect("read").expect("ada");
        assert_eq!(
            store
                .active_client_tokens()
                .expect("clients")
                .into_iter()
                .find(|c| c.name == "laptop")
                .expect("laptop")
                .person_id,
            Some(ada.id)
        );
    }

    /// `client grant <name> assets --catalog acme` grants that catalog only;
    /// `ungrant … --catalog acme` takes it back; an unknown catalog is named.
    #[test]
    fn grant_and_ungrant_one_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let opts = opts_for(&dir, None);
        let env = HashMap::new();
        let (desk, acme) = {
            let s = fleet_core::store::Store::open_with_bus(
                &dir.path().join("state.db"),
                std::sync::Arc::new(fleet_core::events::NoopEventBus),
            )
            .unwrap();
            let org = s.add_org("acme", None, false).unwrap();
            let acme = s.upsert_catalog("acme", "/a", None, Some(org.id)).unwrap();
            (
                s.insert_client_token("desk", "aa11", "full").unwrap().id,
                acme.id,
            )
        };
        client_grant(
            &opts,
            &env,
            "desk",
            crate::Grant::Assets,
            Some("acme"),
            true,
        )
        .unwrap();
        let s = crate::serve::open_store(&opts, &env).unwrap();
        assert!(s.client_may_admin_catalog(desk, acme).unwrap());
        assert!(
            !s.client_is_assets_admin(desk).unwrap(),
            "personal is untouched"
        );
        drop(s);
        client_grant(
            &opts,
            &env,
            "desk",
            crate::Grant::Assets,
            Some("acme"),
            false,
        )
        .unwrap();
        assert!(!crate::serve::open_store(&opts, &env)
            .unwrap()
            .client_may_admin_catalog(desk, acme)
            .unwrap());
        assert!(client_grant(
            &opts,
            &env,
            "desk",
            crate::Grant::Assets,
            Some("nope"),
            true
        )
        .unwrap_err()
        .contains("nope"));
        // Identity sub-project 1: each change is an admin event with no
        // actor (the operator on the hub machine); the refused one is none.
        let ev = crate::serve::open_store(&opts, &env)
            .unwrap()
            .admin_events(&fleet_core::store::AdminEventQuery {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        let on: Vec<(&str, &str, bool)> = ev
            .iter()
            .map(|e| {
                (
                    e.action.as_str(),
                    e.resource_id.as_str(),
                    e.representation["on"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            on,
            [
                ("grant_catalog", "desk", false),
                ("grant_catalog", "desk", true)
            ]
        );
        assert!(ev
            .iter()
            .all(|e| e.actor_person.is_none() && e.resource_type == "device"));
    }

    /// `client bind-person` to a new name records the person it creates and
    /// the hand-over.
    #[test]
    fn bind_person_records_the_provision_and_the_hand_over() {
        let dir = tempfile::tempdir().unwrap();
        let opts = opts_for(&dir, None);
        let env = HashMap::new();
        {
            let s = fleet_core::store::Store::open_with_bus(
                &dir.path().join("state.db"),
                std::sync::Arc::new(fleet_core::events::NoopEventBus),
            )
            .unwrap();
            s.insert_client_token("desk", "aa11", "full").unwrap();
        }
        client_bind_person(&opts, &env, "desk", Some("ada")).unwrap();
        let s = crate::serve::open_store(&opts, &env).unwrap();
        let ada = s.get_person_by_name("ada").unwrap().unwrap();
        let ev = s
            .admin_events(&fleet_core::store::AdminEventQuery {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        let got: Vec<(&str, &str, &str)> = ev
            .iter()
            .map(|e| {
                (
                    e.action.as_str(),
                    e.resource_type.as_str(),
                    e.resource_id.as_str(),
                )
            })
            .collect();
        let ada_id = ada.id.to_string();
        assert_eq!(
            got,
            [
                ("set_device_person", "device", "desk"),
                ("provision", "person", ada_id.as_str()),
            ]
        );
        assert_eq!(ev[0].representation["person_id"], ada.id);
    }

    /// `--catalog personal` is the default grant: the personal catalog, and
    /// `ungrant … --catalog personal` takes it back.
    #[test]
    fn grant_and_ungrant_the_personal_catalog_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let opts = opts_for(&dir, None);
        let env = HashMap::new();
        let (desk, personal) = {
            let s = fleet_core::store::Store::open_with_bus(
                &dir.path().join("state.db"),
                std::sync::Arc::new(fleet_core::events::NoopEventBus),
            )
            .unwrap();
            let personal = s.upsert_catalog("personal", "/p", None, None).unwrap();
            let desk = s.insert_client_token("desk", "aa11", "full").unwrap().id;
            // The personal grant is a person's realm role (identity
            // sub-project 1), so the device must be somebody's.
            let dee = s.create_person("dee", None).unwrap().id;
            s.set_client_person("desk", Some(dee)).unwrap();
            (desk, personal.id)
        };
        let grant = |on| {
            client_grant(
                &opts,
                &env,
                "desk",
                crate::Grant::Assets,
                Some("personal"),
                on,
            )
        };
        grant(true).unwrap();
        let s = crate::serve::open_store(&opts, &env).unwrap();
        assert!(s.client_is_assets_admin(desk).unwrap());
        assert!(s.client_may_admin_catalog(desk, personal).unwrap());
        drop(s);
        grant(false).unwrap();
        let s = crate::serve::open_store(&opts, &env).unwrap();
        assert!(!s.client_is_assets_admin(desk).unwrap());
        assert!(!s.client_may_admin_catalog(desk, personal).unwrap());
    }
}
