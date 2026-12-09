//! Embedded MCP server — claude-fleet's control API.
//!
//! claude-fleet speaks the Model Context Protocol itself, over a localhost-only
//! streamable-HTTP transport, so an AI assistant can drive it directly. The
//! server is off by default and enabled from Settings; every request must
//! carry a bearer token. See `docs/specs/2026-05-21-control-api-mcp-design.md`.

// `pub(crate)` for `agent::ws`'s tests, which mint a client token the way the
// pairing flow does; the public surface stays the `pub use`s below.
pub(crate) mod auth;
pub mod client_log_route;
mod conn;
pub mod diagnostics_route;
#[cfg(test)]
mod doc_gen;
pub mod downloads_route;
pub mod events_route;
pub mod guard;
pub mod hooks;
mod listener;
pub mod metrics;
pub mod oidc;
pub mod pairing;
pub mod records_route;
pub mod report_route;
pub mod settings;
#[cfg(test)]
mod tests_auth_limit;
#[cfg(test)]
mod tests_token_cache;
mod token_cache;
mod tools;
pub mod update_route;
mod voice_route;
pub mod wire;

use crate::cancel::CancellationRegistry;
use crate::ssh::SshClient;
use crate::store::Store;
use rmcp::transport::streamable_http_server::{
    session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

pub use auth::normalize_allowed_hosts;
pub use auth::Caller;
pub use auth::RealmSets;
#[cfg(test)]
pub use auth::TokenMode;
pub use events_route::{EventFeed, EventHistory, EventSubscriber, EventsState};
pub use guard::{ConfirmNotify, PendingConfirms, RateLimiter};
pub use listener::{NoTls, TlsAcceptor};
pub use pairing::{pair_url, PairingRequest, PendingPairings};
use token_cache::TokenCache;
pub use tools::tool_deadline;
pub use tools::FleetTools;

/// `settings` table keys for the control API.
pub const SETTING_ENABLED: &str = "mcp.enabled";
pub const SETTING_PORT: &str = "mcp.port";
pub const SETTING_TOKEN: &str = "mcp.token";

/// Default localhost port for the control API.
pub const DEFAULT_PORT: u16 = 4180;

/// Live state of the embedded MCP server. Managed as `Mutex<McpRuntime>` so
/// the settings commands can start/stop it and the window-close handler can
/// shut it down.
#[derive(Default)]
pub struct McpRuntime {
    /// Cancellation token of the running server, or `None` when stopped.
    shutdown: Option<CancellationToken>,
    /// The most recent start failure (e.g. port in use), cleared on success.
    last_error: Option<String>,
}

impl McpRuntime {
    /// True while the server is listening.
    pub fn is_running(&self) -> bool {
        self.shutdown.is_some()
    }

    /// The most recent start failure, if the server is not running.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Record a freshly started server, stopping any previous one.
    pub fn set_running(&mut self, shutdown: CancellationToken) {
        self.stop();
        self.shutdown = Some(shutdown);
        self.last_error = None;
    }

    /// Record a start failure (the server is left stopped).
    pub fn set_error(&mut self, message: String) {
        self.stop();
        self.last_error = Some(message);
    }

    /// Stop the running server, if any. Idempotent.
    pub fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            shutdown.cancel();
        }
    }
}

/// Blast-radius state shared between the running server, the Tauri
/// commands that answer confirmation prompts, and tests. Cheap to clone —
/// every field is an `Arc`. Managed in Tauri state so it outlives server
/// restarts (a pending confirmation survives a port change).
#[derive(Clone)]
pub struct McpGuards {
    pub rate: Arc<RateLimiter>,
    /// Per-caller counters behind `GET /metrics`. See [`metrics`] for what is
    /// counted and, more to the point, what is deliberately not.
    pub metrics: Arc<metrics::Metrics>,
    pub confirms: Arc<PendingConfirms>,
    /// Surfaces a confirmation request to the desktop (`mcp:confirm-required`).
    pub notify: ConfirmNotify,
    /// Outstanding pairing codes. It lives here because the two halves of a
    /// pairing sit on opposite sides of the server: the tool that mints a
    /// code reaches it through `FleetTools`' guards, the unauthenticated
    /// `/pair` route that redeems it through its own state. One registry,
    /// one write path. Like the confirmations it outlives a server restart,
    /// so a code minted before a port change is still good.
    pub pairings: Arc<PendingPairings>,
    /// Someone can answer a confirmation here: the desktop's dialog and
    /// Control's cards, or — on a hub — the owner's paired device through
    /// `answer_mcp_confirm` (redesign step 9.2). A server built
    /// [`Self::without_approver`] refuses a call that MUST be confirmed —
    /// the operator's starts and kills (work graph M9.7) — outright rather
    /// than handing out a nonce nobody can approve.
    pub approver: bool,
    /// Single sign-on (`oidc`): pairing a device by signing in with Keycloak
    /// or another OpenID Connect provider. `None` (the default) leaves
    /// `/auth/oidc/*` answering 404.
    pub oidc: Option<Arc<oidc::OidcProvider>>,
}

impl McpGuards {
    pub fn new(notify: ConfirmNotify) -> Self {
        Self {
            rate: Arc::new(RateLimiter::new()),
            metrics: Arc::new(metrics::Metrics::new()),
            confirms: Arc::new(PendingConfirms::new()),
            notify,
            pairings: Arc::new(PendingPairings::new()),
            approver: true,
            oidc: None,
        }
    }

    /// The same guards with single sign-on through `oidc`.
    pub fn with_oidc(mut self, oidc: Option<Arc<oidc::OidcProvider>>) -> Self {
        self.oidc = oidc;
        self
    }

    /// The same guards for a server with no one to approve a confirmation.
    pub fn without_approver(mut self) -> Self {
        self.approver = false;
        self
    }
}

/// Generate a fresh 256-bit bearer token, lowercase-hex-encoded (64 chars).
pub fn generate_token() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut s = String::with_capacity(64);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// A failed bearer is always answered 401, but logged at `warn` once per
/// this interval per address; a repeat inside it is a `debug` line, so a
/// guessing loop costs the hub a hash-map probe and cannot flood the log.
/// Keyed like `/pair` (`pairing::limiter_key`): the peer, or the last
/// `X-Forwarded-For` hop when the peer is a trusted front end (an IPv6
/// address by its /64). Successful requests never touch the bucket.
pub const AUTH_FAIL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// The most addresses the failed-bearer limiter tracks at once. Keys live
/// one [`AUTH_FAIL_INTERVAL`]; past this many, an unseen address is logged
/// at debug — a trusted front end's forwarding header can name a new
/// address every request, and must not grow the map without bound.
pub const AUTH_FAIL_KEYS: usize = 4096;

/// Whatever the addresses, at most one failed-bearer `warn` per this long:
/// ten lines a second is enough to see an attack in the log, and a flood
/// spread over many addresses cannot write more.
pub const AUTH_FAIL_WARN_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// What the auth middleware needs per request: the master token and a way
/// to read the current per-host tokens (they change on provision/rotate
/// without a server restart).
#[derive(Clone)]
struct AuthState {
    master: Arc<String>,
    store: Arc<Mutex<Store>>,
    /// Non-loopback `Host`/`Origin` values accepted besides loopback (see
    /// `auth::check_origin`). Empty on the desktop.
    allowed_hosts: Arc<Vec<String>>,
    /// The hub's in-memory token tables, checked against the store's auth
    /// epoch on every request (see [`TokenCache`]). `None` — the desktop,
    /// tests, a store without a read pool — reads the tables through the
    /// writer per request, as before.
    tokens: Option<Arc<TokenCache>>,
    /// The failed-bearer limiter, keyed `auth:<address>`: its own, so its
    /// horizon stays [`AUTH_FAIL_INTERVAL`] whatever interval another bucket
    /// uses, and a flood never contends with `broadcast_prompt`'s bucket.
    rate: Arc<RateLimiter>,
}

/// How often one expired device's refusal is logged at info.
const EXPIRED_LOG_EVERY_SECS: i64 = 600;

/// Whether the "device token expired" line is due for `client` at `now`:
/// the first time, and then once per [`EXPIRED_LOG_EVERY_SECS`]. Keyed by
/// the client row, so the map holds at most one entry per paired device
/// (and is emptied past 1024, which only costs one extra line each).
fn expired_log_due(client: i64, now: i64) -> bool {
    static LAST: std::sync::LazyLock<Mutex<std::collections::HashMap<i64, i64>>> =
        std::sync::LazyLock::new(Default::default);
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    expired_log_due_in(&mut last, client, now)
}

fn expired_log_due_in(
    last: &mut std::collections::HashMap<i64, i64>,
    client: i64,
    now: i64,
) -> bool {
    if last
        .get(&client)
        .is_some_and(|at| (0..EXPIRED_LOG_EVERY_SECS).contains(&(now - at)))
    {
        return false;
    }
    if last.len() >= 1024 {
        last.clear();
    }
    last.insert(client, now);
    true
}

/// Pull `token=<v>` out of a raw query string. Tokens are hex, so no
/// percent-decoding is needed; anything else simply fails to match.
fn query_token(query: Option<&str>) -> Option<&str> {
    query?
        .split('&')
        .find_map(|kv| kv.strip_prefix("token="))
        .filter(|t| !t.is_empty())
}

/// A derived host token's prefix and resolver for the one route it is good
/// on: the hook token on `/hook` (review w10-5), the voice token on
/// `/voice/capture` (review w01-3); `None` on every other route.
type DerivedResolver = fn(&str, &[crate::store::HostTokenRow]) -> Option<auth::Caller>;
fn derived_resolver(path: &str) -> Option<(&'static str, DerivedResolver)> {
    match path {
        "/hook" => Some((auth::HOOK_TOKEN_PREFIX, auth::resolve_hook_token)),
        "/voice/capture" => Some((auth::VOICE_TOKEN_PREFIX, auth::resolve_voice_token)),
        _ => None,
    }
}

/// Log one rejected request, at warn at most once per
/// [`AUTH_FAIL_INTERVAL`] per address and once per [`AUTH_FAIL_WARN_EVERY`]
/// hub-wide, at debug otherwise. Returns whether it was the warn.
///
/// Every refusal `authorize` answers goes through here, whatever its status
/// (reviews w18-5, w21-2): a 403 for a wrong `Host` / `Origin` and a bad
/// derived (`fhk1_` / `fvc1_`) or legacy `?token=` bearer used to write one
/// unthrottled warn line per request, which on a public hub is a log the
/// sender's request rate fills.
///
/// The throttle is the log's, not the answer's: a repeat inside the
/// interval is still `401` (a client reads 401 as "pair again" and 429 as
/// "the hub is busy, retry" — a revoked desktop must see the first).
fn log_rejection(
    state: &AuthState,
    request: &axum::extract::Request,
    status: axum::http::StatusCode,
    why: &str,
) -> bool {
    let peer = pairing::limiter_key(
        request
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip()),
        request.headers(),
    );
    // The path only: the URI / query can carry the legacy `?token=`.
    let path = request.uri().path();
    if state
        .rate
        .check_capped(&format!("auth:{peer}"), AUTH_FAIL_INTERVAL, AUTH_FAIL_KEYS)
        .is_err()
        || state.rate.check("auth:*", AUTH_FAIL_WARN_EVERY).is_err()
    {
        tracing::debug!(%status, %peer, %path, why, "[mcp] rejected request (repeat, not logged at warn)");
        return false;
    }
    tracing::warn!(%status, %peer, %path, why, "[mcp] rejected request");
    true
}

/// Shared auth middleware for `/mcp` AND `/hook`: DNS-rebinding defense,
/// then bearer → [`Caller`] (master or per-host token), inserted into the
/// request extensions for the MCP handler / hook handler to read.
///
/// `/hook` additionally accepts the token as `?token=` — the form the
/// pre-Track-B `command` hooks used — so a host that has not been
/// re-provisioned yet keeps reporting until it is — but only on a server with
/// an empty Host allowlist (the desktop, a loopback hub). Header form is
/// preferred and the only form the current hook block writes.
async fn authorize(
    axum::extract::State(state): axum::extract::State<AuthState>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, axum::http::StatusCode> {
    use axum::http::StatusCode;
    // The hub's cache first: it re-reads the auth epoch on a read-only
    // connection per request, so a token revoked by any process is gone from
    // the rows it returns on the next request — without the writer's lock.
    let cached = state
        .tokens
        .as_ref()
        .and_then(|cache| match cache.tokens() {
            Ok(rows) => Some(rows),
            Err(e) => {
                tracing::warn!(
                    error = %e.message,
                    "[mcp] token cache unavailable; reading the token tables through the writer"
                );
                None
            }
        });
    // Otherwise a sync lock on the writer, released before the next `.await`
    // — never held across one. `active_client_tokens` drops revoked
    // pairings, so a revoked client token simply stops resolving on the next
    // request. The hub's personal owner (multi-user M1) is read on the same
    // pass as the rows, here as in the cache: it decides
    // `Caller::is_personal_owner`, and a failed read yields `None`, which is
    // the fail-closed answer (T1) rather than a guess.
    let rows = match cached {
        Some(rows) => rows,
        None => {
            let s = state
                .store
                .lock()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            token_cache::AuthRows {
                hosts: Arc::new(s.list_host_tokens().unwrap_or_default()),
                clients: Arc::new(s.auth_client_tokens().unwrap_or_default()),
                controls: Arc::new(s.auth_control_tokens().unwrap_or_default()),
                personal_owner: s.personal_owner_id().unwrap_or_default(),
                // Empty sets on a failed read: no device holds a realm role
                // (fail closed).
                realm: s
                    .realm_sets()
                    .map(token_cache::RealmSets::from_vecs)
                    .unwrap_or_default(),
                // On a failed read, the policy of the cache's last good
                // snapshot when there is a cache (all off would let every
                // idle device back in); with no cache, all off, logged.
                device_policy: match s.device_token_policy() {
                    Ok(p) => p,
                    Err(e) => match state.tokens.as_ref() {
                        Some(cache) => {
                            tracing::warn!(
                                error = %e.message,
                                "[mcp] could not read the device-token policy; using the last one read"
                            );
                            cache.last_device_policy()
                        }
                        None => {
                            tracing::warn!(
                                error = %e.message,
                                "[mcp] could not read the device-token policy; no device expires on this request"
                            );
                            auth::DeviceTokenPolicy::default()
                        }
                    },
                },
            }
        }
    };
    let personal_owner = rows.personal_owner;
    // A bearer derived from a host token for this route, with its resolver.
    let derived = derived_resolver(request.uri().path()).and_then(|(prefix, resolve)| {
        auth::bearer_token(request.headers().get(axum::http::header::AUTHORIZATION))
            .filter(|t| t.starts_with(prefix))
            .map(|t| (t, resolve))
    });
    let mut caller = match auth::check_request(
        request.headers(),
        &state.master,
        &rows.hosts,
        &rows.clients,
        &rows.controls,
        &state.allowed_hosts,
        personal_owner,
    ) {
        Ok(c) => c,
        // Header missing/unknown on /hook: try the legacy query form. Only
        // the MASTER token is accepted here — that is the only token the
        // pre-0.3 `curl …?token=` command hooks ever carried, and a per-host
        // token must never travel in a URL. TRANSITIONAL: removed in 0.4;
        // re-provision every host before then. Only with an empty Host
        // allowlist (desktop / loopback hub): a public hub's master token
        // must never be accepted from a URL that proxies and logs can see.
        // A token derived from a host token, each good on one route only:
        // the hook-only token (review w10-5) on `/hook`, and the host
        // recorder's voice token (review w01-3) on `/voice/capture`, whose
        // handler demands a host caller and refuses peers (review w18-1).
        Err(StatusCode::UNAUTHORIZED) if derived.is_some() => derived
            .and_then(|(token, resolve)| resolve(token, &rows.hosts))
            .ok_or_else(|| {
                log_rejection(
                    &state,
                    &request,
                    StatusCode::UNAUTHORIZED,
                    "unknown derived token",
                );
                StatusCode::UNAUTHORIZED
            })?,
        Err(StatusCode::UNAUTHORIZED)
            if request.uri().path() == "/hook" && state.allowed_hosts.is_empty() =>
        {
            // No host rows and no client rows are passed: only the master
            // token can satisfy this legacy path.
            query_token(request.uri().query())
                .and_then(|t| auth::resolve_token(t, &state.master, &[], &[], personal_owner))
                .ok_or_else(|| {
                    log_rejection(&state, &request, StatusCode::UNAUTHORIZED, "no valid token");
                    StatusCode::UNAUTHORIZED
                })?
        }
        Err(status) => {
            log_rejection(&state, &request, status, "bad or missing credentials");
            return Err(status);
        }
    };
    // Identity sub-project 1: the caller's realm roles, before any gate
    // reads them — for the `/hook?token=` fallback as for the header form.
    auth::apply_realm(&mut caller, &rows.realm);
    // Identity sub-project 1: a paired device's token expires after
    // `auth.device_token_ttl_days` unused, or `auth.device_token_max_age_days`
    // after pairing — a 401 like an unknown token, so the app pairs again.
    // Before the liveness stamp below, which must never revive it. Only a
    // device is a client caller: the master, host and named tokens are not.
    if let Some(client) = caller.client.as_ref() {
        let now = crate::store::now_unix();
        if let Some(row) = rows.clients.iter().find(|r| r.id == client.id) {
            // The cached row's `last_seen_at` is as old as its snapshot (a
            // stamp moves no epoch); this process's own stamps are newer.
            let seen = state.tokens.as_ref().and_then(|c| c.last_touched(row.id));
            let expired = if seen > row.last_seen_at {
                let row = crate::store::ClientTokenRow {
                    last_seen_at: seen,
                    ..row.clone()
                };
                auth::device_token_expired(&row, &rows.device_policy, now)
            } else {
                auth::device_token_expired(row, &rows.device_policy, now)
            };
            if expired {
                // Once per device per `EXPIRED_LOG_EVERY_SECS`: a desktop
                // left open past the limit keeps polling, and each request
                // wrote this line (review w45-5).
                if expired_log_due(client.id, now) {
                    tracing::info!(device = %client.name, "[mcp] device token expired; pair again");
                } else {
                    tracing::debug!(device = %client.name, "[mcp] device token expired (repeat)");
                }
                return Err(StatusCode::UNAUTHORIZED);
            }
        }
    }
    // Liveness for the pairing UI ("last seen"). Best-effort and rate-limited
    // in the store (at most one write a minute per client); a second brief
    // sync lock, again released before the `.await` below.
    if let Some(client) = caller.client.as_ref() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        match state.tokens.as_ref() {
            // The hub: the same minute, gated in memory so a request that is
            // not due never touches the writer, and `try_lock` so one that
            // is never waits on it — a stamp the writer was too busy for is
            // retried by the next request.
            Some(cache) => {
                if let Some(prev) = cache.touch_due(client.id, now) {
                    match state.store.try_lock() {
                        Ok(s) => {
                            if let Err(e) = s.touch_client_token(client.id, now) {
                                tracing::debug!(
                                    error = %e.message,
                                    "[mcp] could not touch client token"
                                );
                            }
                            record_client_header(&s, &caller, request.headers(), now);
                        }
                        Err(_) => cache.untouch(client.id, prev),
                    }
                }
            }
            None => {
                if let Ok(s) = state.store.lock() {
                    if let Err(e) = s.touch_client_token(client.id, now) {
                        tracing::debug!(error = %e.message, "[mcp] could not touch client token");
                    }
                    record_client_header(&s, &caller, request.headers(), now);
                }
            }
        }
    }
    // A host token's "last used" for the Control API tokens table (Orbit
    // Fleet 11.4): the same once-a-minute, never-wait stamp as a client's,
    // which moves no auth epoch (migration 126).
    if let (None, Some(alias)) = (caller.client.as_ref(), caller.host_alias.as_deref()) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let stamp = |s: &crate::store::Store| {
            if let Err(e) = s.touch_host_token(alias, now) {
                tracing::debug!(error = %e.message, "[mcp] could not touch host token");
            }
        };
        match state.tokens.as_ref() {
            Some(cache) => {
                if let Some(prev) = cache.host_touch_due(alias, now) {
                    match state.store.try_lock() {
                        Ok(s) => stamp(&s),
                        Err(_) => cache.host_untouch(alias, prev),
                    }
                }
            }
            None => {
                if let Ok(s) = state.store.lock() {
                    stamp(&s);
                }
            }
        }
    }
    // A named token (G2.8) is for a script on the tool surface: `/mcp` and
    // `/mcp/json` only. `/hook` is Claude Code's own callback, and a stream
    // (`/events`, the voice relay) outlives the per-request expiry and revoke
    // checks, so every other route refuses it.
    if caller.api.is_some() && !matches!(request.uri().path(), "/mcp" | "/mcp/json") {
        return Err(StatusCode::FORBIDDEN);
    }
    // A named token's "last used" (G2.8): the same once-a-minute,
    // never-wait stamp, which moves no auth epoch (migration 157).
    if let Some(api) = caller.api.as_ref() {
        let now = crate::store::now_unix();
        let stamp = |s: &crate::store::Store| {
            if let Err(e) = s.touch_control_token(api.id, now) {
                tracing::debug!(error = %e.message, "[mcp] could not touch a named token");
            }
        };
        match state.tokens.as_ref() {
            Some(cache) => {
                if let Some(prev) = cache.control_touch_due(api.id, now) {
                    match state.store.try_lock() {
                        Ok(s) => stamp(&s),
                        Err(_) => cache.control_untouch(api.id, prev),
                    }
                }
            }
            None => {
                if let Ok(s) = state.store.lock() {
                    stamp(&s);
                }
            }
        }
    }
    // The pane proof (multi-user M1, R6-i): `X-Fleet-Pane` carries the
    // caller's `$TMUX_PANE`, put there by the `claude-fleet` MCP entry's
    // headers (`service::provision::merge_mcp_entry`). It is read HERE, on
    // the connection, rather than as an argument on a handful of tools, so
    // every tool can ask "is this the one row whose pane the caller can
    // prove it is in".
    //
    // `mcp::hooks::pane_header` is called rather than reimplemented: it is
    // the validator the `/hook` path already uses (`%` + digits, bounded,
    // rejecting an unexpanded `${TMUX_PANE:-}` literal and an empty value)
    // and `pane_header_accepts_only_tmux_pane_ids` pins it. Two validators
    // for one header is how the two answers drift apart.
    caller.pane = hooks::pane_header(request.headers());
    request.extensions_mut().insert(caller);
    Ok(next.run(request).await)
}

/// What a client's `X-Fleet-Client` says it runs (update design §6.3), on
/// the same once-a-minute beat as its `last_seen_at`. Best effort: a missing
/// or garbled header records nothing.
fn record_client_header(
    s: &crate::store::Store,
    caller: &auth::Caller,
    headers: &axum::http::HeaderMap,
    now: i64,
) {
    let Some(h) = headers
        .get(fleet_update::client_header::CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(fleet_update::client_header::ClientHeader::parse)
    else {
        return;
    };
    if let Err(e) = crate::service::update::record_client_header(s, caller, &h, now) {
        tracing::debug!(error = %e.message, "[mcp] could not record X-Fleet-Client");
    }
}

/// The liveness body, exactly as `/healthz` answers it.
pub(crate) const HEALTHZ_BODY: &str = "fleet-hub ok\n";

/// `GET /healthz` — a liveness probe, deliberately **unauthenticated**.
///
/// It is the one route outside the [`authorize`] layer: no bearer token, no
/// `Host`/`Origin` allowlist. That is safe because it reveals nothing — it
/// never touches the store and never names a version, a host, a session or
/// any setting; it answers a fixed string that only means "this process is
/// accepting HTTP". Container health checks (`fleet-hub healthcheck`, Docker's
/// `HEALTHCHECK`) can therefore probe it without a credential and without
/// filling the log with rejected requests.
async fn healthz() -> impl axum::response::IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        HEALTHZ_BODY,
    )
}

/// The largest `/mcp` request body the hub reads. Far above any other tool
/// call (prompts and clipboard text cap at 64 KiB, a repo file at 512 KiB,
/// JSON escaping at most doubles them); the one call that needs more is
/// `work_link { attach }`, a task attachment as base64, so the cap is the
/// larger of 8 MiB and an attachment at its ceiling on the wire
/// ([`crate::store::ATTACHMENT_WIRE_BYTES`]).
pub(crate) const MCP_BODY_MAX: usize = if crate::store::ATTACHMENT_WIRE_BYTES > 8 * 1024 * 1024 {
    crate::store::ATTACHMENT_WIRE_BYTES
} else {
    8 * 1024 * 1024
};

/// Buffers an `/mcp` request body up to [`MCP_BODY_MAX`] and answers 413
/// past it, before the MCP service sees the request. A declared
/// `Content-Length` over the cap is refused without reading a byte.
async fn limit_mcp_body(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let too_large = || {
        (
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body over {MCP_BODY_MAX} bytes\n"),
        )
            .into_response()
    };
    let declared = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MCP_BODY_MAX as u64) {
        return too_large();
    }
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MCP_BODY_MAX).await else {
        return too_large();
    };
    next.run(axum::extract::Request::from_parts(
        parts,
        axum::body::Body::from(bytes),
    ))
    .await
}

/// Build the axum app: `/mcp` and `/mcp/json` (rmcp services), `/hook`,
/// `/report` and `/reports` behind [`authorize`], plus the unauthenticated
/// `/healthz` liveness and `/pair` exchange routes. Shared by `start` and the
/// routing test.
///
/// `mcp_json_service` is the same tool surface answering unframed
/// `application/json` instead of SSE — see [`streamable_service`] for why
/// that is a second mount rather than a flag on the first. `None` leaves the
/// path unrouted, which is what every test that does not exercise it passes.
#[allow(clippy::too_many_arguments)]
fn build_app(
    metrics_state: metrics::MetricsState,
    mcp_service: axum::routing::MethodRouter<hooks::HookState>,
    mcp_json_service: Option<axum::routing::MethodRouter<hooks::HookState>>,
    hook_state: hooks::HookState,
    auth_state: AuthState,
    pair_state: pairing::PairState,
    events_state: EventsState,
    agent_state: crate::agent::ws::AgentWsState,
    report_state: report_route::ReportState,
) -> axum::Router {
    // The MCP streamable-HTTP service is mounted with `route_service` at the
    // exact `/mcp` path — NOT `nest_service("/", …)` under `nest("/mcp", …)`.
    // axum 0.8 panics on nesting a service at the root; that panic fired
    // inside the spawned serve task *after* the listener had bound, so
    // `start` returned Ok and the UI showed the server "running" while
    // nothing was actually accepting connections.
    let mut mcp_routes = axum::Router::new().route("/mcp", mcp_service);
    // A sibling path, not a header switch: rmcp's `json_response` is a
    // per-service flag (`StreamableHttpServerConfig`), so the two answer
    // shapes cannot share one mount. `/mcp` keeps SSE framing for the long
    // polls whose keep-alive rides it; `/mcp/json` is for a client that wants
    // a body a proxy will compress.
    if let Some(json_service) = mcp_json_service {
        mcp_routes = mcp_routes.route("/mcp/json", json_service);
    }
    // rmcp reads a request body whole, with no limit, and axum's
    // `DefaultBodyLimit` binds only its own extractors, never a mounted
    // service; so without this cap one huge POST from any valid token
    // buffered until the hub ran out of memory.
    let mcp_routes = mcp_routes.layer(axum::middleware::from_fn(limit_mcp_body));
    let authorized = mcp_routes
        .route("/hook", axum::routing::post(hooks::handle_hook))
        .with_state(hook_state)
        // `/events` carries its own state, so it is a second router merged in
        // BEFORE the `authorize` layer — which is what puts the change stream
        // behind the same bearer token as `/mcp`, unlike `/healthz` and
        // `/pair` below. See `events_route`.
        .merge(
            axum::Router::new()
                .route("/events", axum::routing::get(events_route::handle_events))
                .with_state(events_state),
        )
        // `/metrics` is authorized like the rest and then master-gated inside
        // the handler: a per-host token and a paired phone are both callers it
        // reports ON, so one reading the others' figures would make a
        // read-only device a traffic monitor for the operator's own work.
        .merge(
            axum::Router::new()
                .route("/metrics", axum::routing::get(metrics::handle_metrics))
                .with_state(metrics_state),
        )
        // `/agent` likewise carries its own state, and likewise belongs BEHIND
        // `authorize`: the upgrade needs a valid bearer token, and the handler
        // then reads the `Caller` this layer inserted to learn which host is
        // dialling in. An agent is a host, so nothing but a per-host token gets
        // past it — see `crate::agent::ws`.
        .merge(
            axum::Router::new()
                .route("/agent", axum::routing::get(crate::agent::ws::handle_agent))
                .with_state(agent_state),
        )
        // `/report` and `/reports` carry their own state and sit behind
        // `authorize` like `/events`: a phone posts its errors with its own
        // token; only the master reads them. The body cap is the spec's.
        .merge(
            axum::Router::new()
                .route("/report", axum::routing::post(report_route::handle_report))
                .route("/reports", axum::routing::get(report_route::handle_reports))
                .layer(axum::extract::DefaultBodyLimit::max(
                    fleet_proto::report::BODY_MAX,
                ))
                .with_state(report_state.clone()),
        )
        // `/log`: an app's own log, sent when the self debug agent asks.
        // Behind `authorize` like `/report`, with a larger body cap.
        .merge(
            axum::Router::new()
                .route("/log", axum::routing::post(client_log_route::handle_log))
                .layer(axum::extract::DefaultBodyLimit::max(
                    client_log_route::BODY_MAX,
                ))
                .with_state(report_state.clone()),
        )
        // `/downloads/<id>`: a ready file download's bytes, streamed. Behind
        // `authorize`; the handler applies the caller's scope.
        .merge(
            axum::Router::new()
                .route(
                    "/downloads/{id}",
                    axum::routing::get(downloads_route::handle_download),
                )
                .with_state(report_state.clone()),
        )
        // The microphone relay (voice relay F1): a host's recorder reads a
        // session's audio; a person's device supplies it over a websocket.
        .merge(
            axum::Router::new()
                .route(
                    "/voice/capture",
                    axum::routing::get(voice_route::handle_capture),
                )
                .route(
                    "/voice/source",
                    axum::routing::get(voice_route::handle_source),
                )
                .with_state(report_state.clone()),
        )
        // `/update/check` and `/update/report`: the frozen update wire
        // (update-channel design §6). Behind `authorize` like `/report`, and
        // the one door an `updater` token has.
        .merge(
            axum::Router::new()
                .route(
                    "/update/check",
                    axum::routing::post(update_route::handle_check),
                )
                .route(
                    "/update/report",
                    axum::routing::post(update_route::handle_report),
                )
                .route(
                    "/update/artifact/{sha256}",
                    axum::routing::get(update_route::handle_artifact),
                )
                .layer(axum::extract::DefaultBodyLimit::max(update_route::BODY_MAX))
                .with_state(report_state.clone()),
        )
        .layer(axum::middleware::from_fn_with_state(auth_state, authorize));
    // `/healthz` and `/pair` are registered on a SEPARATE router merged after
    // the layered one: in axum 0.8 `.layer` wraps only the routes added
    // before it, so merging afterwards is what keeps these two outside
    // `authorize` while every other route stays behind it.
    //
    // `/pair` is unauthenticated on purpose and it is NOT a second liveness
    // probe: it is how a client gets its first credential, so it cannot be
    // made to present one. What stands in for the bearer token is the pairing
    // code — single-use, minutes-long, minted by a master-token holder at a
    // terminal, compared in constant time and rate-limited per address (see
    // [`pairing::handle_pair`]). It is also outside the `Host`/`Origin`
    // allowlist, like `/healthz`: a phone scanning a QR may well reach the
    // hub by a name nobody listed, and the code — not the Host header — is
    // what authorizes the exchange.
    axum::Router::new()
        .route("/healthz", axum::routing::get(healthz))
        // `/update/poke`: the release workflow's "something was published".
        // Outside `authorize` because GitHub holds no hub token; all it can
        // cause is a rate-limited re-read of the signed channel
        // (`update_route::handle_poke`).
        .route(
            "/update/poke",
            axum::routing::post(update_route::handle_poke).with_state(report_state.clone()),
        )
        // `/agent-records`: a fleet agent run's `fleet-records` server.
        // Outside `authorize` on purpose: what it takes is a RUN token
        // (`service::fleet_agents::records`), which no hub token is and
        // which opens one rule's fleet stores for one run, read-only.
        .route(
            crate::service::fleet_agents::records::ROUTE,
            axum::routing::post(records_route::handle_records)
                .layer(axum::extract::DefaultBodyLimit::max(
                    records_route::BODY_MAX,
                ))
                .with_state(report_state.clone()),
        )
        // `/agent-diagnostics`: a self debug run's `fleet-diagnostics`
        // server. Outside `authorize` for the same reason: a RUN token
        // (`service::fleet_agents::diagnostics`), read-only, one run.
        .route(
            crate::service::fleet_agents::diagnostics::ROUTE,
            axum::routing::post(diagnostics_route::handle_diagnostics)
                .layer(axum::extract::DefaultBodyLimit::max(
                    diagnostics_route::BODY_MAX,
                ))
                .with_state(report_state),
        )
        .route(
            "/pair",
            // GET is the page a camera scan lands on (static, no JavaScript,
            // no secret — the code lives in the fragment, which the browser
            // never sends); POST is the exchange itself.
            axum::routing::get(pairing::handle_pair_page)
                .post(pairing::handle_pair)
                .with_state(pair_state.clone()),
        )
        // Single sign-on (`oidc`) ends in a pairing code, so it stands where
        // `/pair` stands and for the same reason: whoever signs in has no
        // credential yet. What authorizes the exchange is the provider's
        // ID token, taken straight from its token endpoint; without a
        // configured provider both answer 404.
        .route(
            "/auth/oidc/start",
            axum::routing::get(oidc::handle_start).with_state(pair_state.clone()),
        )
        .route(
            "/auth/oidc/callback",
            axum::routing::get(oidc::handle_callback).with_state(pair_state),
        )
        .merge(authorized)
}

/// Test-only: the real app — the real [`authorize`] layer over the real
/// routes — on an in-memory store.
///
/// It exists for `crate::agent::ws`'s tests and the `fleet-agent-e2e` crate
/// (through the `testkit` feature), which dial `/agent` over a real socket
/// and must go through the SAME auth as production rather than a hand-built
/// router that could differ from it. `/mcp` answers a stub, since nothing
/// here drives a tool call.
#[cfg(any(test, feature = "testkit"))]
pub fn test_app(
    store: Arc<Mutex<Store>>,
    master: &str,
    agent_state: crate::agent::ws::AgentWsState,
) -> axum::Router {
    build_app(
        metrics::MetricsState {
            metrics: Arc::new(metrics::Metrics::new()),
            streams: guard::LongPollLimiter::new(guard::MAX_LONG_POLLS_PER_CALLER),
            store: Arc::clone(&store),
            read_pool: None,
            stats: crate::service::tick::tick_stats(),
        },
        axum::routing::any(|| async { "MCP_OK" }),
        None,
        hooks::HookState {
            store: Arc::clone(&store),
            ssh: Arc::new(SshClient::new()),
        },
        AuthState {
            master: Arc::new(master.to_string()),
            store: Arc::clone(&store),
            allowed_hosts: Arc::new(vec![]),
            tokens: None,
            rate: Arc::new(RateLimiter::new()),
        },
        pairing::PairState::new(
            Arc::clone(&store),
            Arc::new(pairing::PendingPairings::new()),
            Arc::new(RateLimiter::new()),
            "http://127.0.0.1".to_string(),
        ),
        EventsState::disabled(),
        agent_state,
        report_route::ReportState::new(Arc::clone(&store)),
    )
}

/// Which answer shape a mount produces. The two differ in one rmcp config
/// flag and in what follows from it — same tools, same auth, same Host
/// allowlist; only the SSE mount can carry `notifications/tools/list_changed`
/// ahead of a result, so only it advertises `listChanged`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Framing {
    /// `text/event-stream`, the JSON-RPC body on a `data:` line.
    Sse,
    /// `application/json`, the body as it is.
    Json,
}

/// The stateless rmcp service behind `/mcp` and `/mcp/json`.
///
/// Stateless means every POST is a self-contained JSON-RPC exchange served by
/// a fresh `FleetTools` clone: no `Mcp-Session-Id` is issued or required, and
/// `GET`/`DELETE` are refused (405). The one server-initiated message it has,
/// `notifications/tools/list_changed`, rides the next `tools/call`'s own SSE
/// response (see `tools::list_changed`), so a session would buy nothing and
/// cost a reconnect after every app restart, port or token change, or tunnel
/// bounce.
///
/// rmcp keeps its own DNS-rebinding Host check, separate from fleet's
/// `authorize` layer, and by default it admits only loopback Hosts. A Host
/// that fleet's allowlist admits must also be on rmcp's list, or rmcp answers
/// 403 after fleet already let the request through. So rmcp gets the loopback
/// names followed by the same normalized `allowed_hosts` the `AuthState`
/// holds. The list is never empty (an empty list would make rmcp allow every
/// Host). Origin stays unchecked by rmcp: `authorize` enforces it first.
///
/// # Why the framing is a second mount rather than content negotiation
///
/// A phone pays for SSE framing twice. Once in bytes: the body is JSON
/// escaped inside a JSON string, measured at 9–12 % of each list answer.
/// And once in compression, which is the larger half — neither Caddy nor
/// Cloudflare will compress `text/event-stream`, by design and correctly, so
/// today *nothing* on this API is ever compressed. Measured on the live hub,
/// `gzip -9` over the captured bodies: `list_sessions {summary:false}`
/// 51 968 → 7 767 B, `list_projects` 7 660 → 1 308 B, `list_hosts`
/// 1 707 → 475 B. A phone's cold start is three of those calls: 61 335 B
/// today, ~9 550 B once a proxy may compress them.
///
/// The SSE mount cannot simply be switched over, because its framing is load
/// bearing: `wait_for_session` and `run_prompt` are long polls whose 15 s
/// keep-alive is what holds a reverse tunnel open. And rmcp's flag is
/// per-service rather than per-request (`StreamableHttpServerConfig::
/// with_json_response`), so one mount cannot answer both. Hence two paths,
/// from one `FleetTools`, behind one `authorize` layer.
pub(crate) fn streamable_service(
    tools: FleetTools,
    cancel: CancellationToken,
    allowed_hosts: &[String],
    framing: Framing,
) -> StreamableHttpService<FleetTools, NeverSessionManager> {
    let rmcp_hosts: Vec<String> = ["localhost", "127.0.0.1", "::1"]
        .into_iter()
        .map(str::to_string)
        .chain(allowed_hosts.iter().cloned())
        .collect();
    let tools = tools.for_framing(framing);
    StreamableHttpService::new(
        move || Ok(tools.clone()),
        NeverSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_stateful_mode(false)
            .with_cancellation_token(cancel)
            .with_allowed_hosts(rmcp_hosts)
            .with_json_response(framing == Framing::Json),
    )
}

/// Bind the listener and spawn the serve loop. Returns the server's
/// cancellation token on success; an `Err` carries a human-readable bind
/// failure (e.g. port in use).
// The desktop always passes loopback + an empty allowlist; only the `fleet-hub`
// daemon binds a routable address and a non-empty allowlist, and only behind
// TLS or an explicit `--allow-plaintext` (see `crates/fleet-hub`, `docs/hub.md`).
#[allow(clippy::too_many_arguments)]
pub async fn start(
    store: Arc<Mutex<Store>>,
    ssh: Arc<SshClient>,
    reg: Arc<CancellationRegistry>,
    tunnels: Arc<crate::service::tunnel::TunnelSupervisor>,
    guards: McpGuards,
    bind: std::net::IpAddr,
    port: u16,
    token: String,
    allowed_hosts: Vec<String>,
) -> Result<CancellationToken, String> {
    start_with_handle(
        store,
        ssh,
        reg,
        tunnels,
        guards,
        bind,
        port,
        token,
        allowed_hosts,
        // The desktop streams row changes to its own frontend over Tauri
        // events, not over HTTP: `/events` there answers 503.
        None,
    )
    .await
    .map(|(shutdown, _serve)| shutdown)
}

/// [`start`], also handing back the serve task, which finishes once in-flight
/// requests have drained after the token is cancelled. `fleet-hub` awaits it
/// on shutdown; the desktop drops it (dropping a `JoinHandle` detaches the
/// task, it does not abort it).
#[allow(clippy::too_many_arguments)]
pub async fn start_with_handle(
    store: Arc<Mutex<Store>>,
    ssh: Arc<SshClient>,
    reg: Arc<CancellationRegistry>,
    tunnels: Arc<crate::service::tunnel::TunnelSupervisor>,
    guards: McpGuards,
    bind: std::net::IpAddr,
    port: u16,
    token: String,
    allowed_hosts: Vec<String>,
    // Hands `GET /events` a fresh subscription per connection. `None` on a
    // server whose store does not publish to a broadcast bus (the desktop),
    // where `/events` answers 503.
    events: Option<EventFeed>,
) -> Result<(CancellationToken, tokio::task::JoinHandle<()>), String> {
    let addr = SocketAddr::from((bind, port));
    // A restart on the same port binds right after the previous server was
    // told to stop, and its accept task may not have run yet to drop its
    // listener (review w19-6): give "address in use" half a second.
    let mut tries = 0;
    let listener = loop {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => break l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tries < 10 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(e) => return Err(format!("could not bind {addr}: {e}")),
        }
    };
    start_with_listener(
        store,
        ssh,
        reg,
        tunnels,
        guards,
        listener,
        token,
        allowed_hosts,
        events,
        // The desktop reads through its one writer, as before.
        None,
        None::<NoTls>,
    )
    .await
}

/// [`start_with_handle`] on a listener the caller has already bound, and —
/// when `tls` is `Some` — behind the caller's TLS acceptor.
///
/// This is the variant `fleet-hub` uses to serve HTTPS from the daemon itself:
/// the TLS stack stays in the hub (see [`listener`]), and everything below the
/// accept loop is the same server the desktop runs. The plain-HTTP path is
/// unchanged — `axum::serve` is still handed the `TcpListener` directly.
///
/// `read_pool` is the hub's read-only connections on the same `state.db`
/// ([`crate::store::ReadPool`]): with it, `authorize` checks tokens against
/// an in-memory [`TokenCache`] and the plain read tools read off the writer.
/// `None` keeps every read on `store`, as the desktop does.
#[allow(clippy::too_many_arguments)]
pub async fn start_with_listener<A: TlsAcceptor>(
    store: Arc<Mutex<Store>>,
    ssh: Arc<SshClient>,
    reg: Arc<CancellationRegistry>,
    tunnels: Arc<crate::service::tunnel::TunnelSupervisor>,
    guards: McpGuards,
    listener: tokio::net::TcpListener,
    token: String,
    allowed_hosts: Vec<String>,
    events: Option<EventFeed>,
    read_pool: Option<Arc<crate::store::ReadPool>>,
    tls: Option<A>,
) -> Result<(CancellationToken, tokio::task::JoinHandle<()>), String> {
    // The bound address, not a requested one: with the listener already open
    // there is nothing left to guess, and an ephemeral (`:0`) bind reports the
    // port it actually got. For every caller that named a port this is the
    // address it asked for.
    let addr = listener
        .local_addr()
        .map_err(|e| format!("could not read the listening address: {e}"))?;
    let port = addr.port();

    let shutdown = CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    // Where a freshly paired client is told to come back. The public URL when
    // one is configured, else this server's own loopback base on the port it
    // actually bound (not the stored `mcp.port`, which a `--port` flag can
    // override). A malformed stored URL falls back to loopback rather than
    // failing the start: an unusable `hub` field is better than no hub.
    let base_url = {
        let public = store
            .lock()
            .ok()
            .and_then(|s| s.get_setting(crate::service::hub::SETTING_PUBLIC_URL).ok())
            .flatten()
            .filter(|u| !u.trim().is_empty());
        let loopback = || crate::service::hub::HubBase::loopback(port).url;
        match public {
            Some(u) => crate::service::hub::HubBase::public(&u, port)
                .map(|b| b.url)
                .unwrap_or_else(|_| loopback()),
            None => loopback(),
        }
    };
    // Normalized once and shared: fleet's `authorize` layer and rmcp's own
    // Host check must admit exactly the same hosts.
    let allowed_hosts = auth::normalize_allowed_hosts(&allowed_hosts);
    let serve_task = crate::rt::spawn(async move {
        // Taken before `store` is moved into `FleetTools` below: `/events`
        // re-reads it to notice a client revoked mid-stream.
        let events_store = Arc::clone(&store);
        // Likewise taken before `ssh` is moved into `FleetTools`: `/agent`
        // registers on the very registry this client routes agent hosts
        // through. `None` when the embedder built an SSH-only client.
        let agent_registry = ssh.agent_registry().cloned();
        // Each live agent connection's token is re-checked against the store.
        let agents_store = Arc::clone(&store);
        // Likewise taken before `store` is moved into `FleetTools`: `/report`
        // and `/reports` keep their own handle to the store.
        let reports_store = Arc::clone(&store);
        // And `/agent-diagnostics` reads hosts through the same client.
        let reports_ssh = Arc::clone(&ssh);
        let hook_state = hooks::HookState {
            store: Arc::clone(&store),
            ssh: Arc::clone(&ssh),
        };
        // Built from the store now; a store the pool cannot read keeps the
        // per-request read through the writer rather than refusing to serve.
        let tokens = read_pool.as_ref().and_then(|pool| {
            TokenCache::new(Arc::clone(pool))
                .map(Arc::new)
                .map_err(|e| {
                    tracing::warn!(
                        error = %e.message,
                        "[mcp] token cache unavailable; authorizing through the writer"
                    )
                })
                .ok()
        });
        let auth_state = AuthState {
            master: Arc::new(token),
            store: Arc::clone(&store),
            allowed_hosts: Arc::new(allowed_hosts.clone()),
            tokens,
            rate: Arc::new(RateLimiter::new()),
        };
        let pair_state = pairing::PairState::new(
            Arc::clone(&store),
            Arc::clone(&guards.pairings),
            Arc::clone(&guards.rate),
            base_url,
        )
        .with_oidc(guards.oidc.clone());
        // Cloned before `guards` moves into `FleetTools`: the route and the
        // tool router must write and read the same counters.
        let metrics_for_route = Arc::clone(&guards.metrics);
        // Same reason, for the `/metrics` process gauges (`HubGauges::read`):
        // the writer `Arc` moves into `FleetTools` just below.
        let store_for_metrics = Arc::clone(&store);
        let read_pool_for_metrics = read_pool.clone();
        let events_state =
            EventsState::new(events, events_store).with_shutdown(serve_shutdown.child_token());
        let tools = FleetTools::new(store, ssh, reg, tunnels, guards).with_read_pool(read_pool);
        let service = streamable_service(
            tools.clone(),
            serve_shutdown.child_token(),
            &allowed_hosts,
            Framing::Sse,
        );
        let json_service = streamable_service(
            tools,
            serve_shutdown.child_token(),
            &allowed_hosts,
            Framing::Json,
        );
        let app = build_app(
            metrics::MetricsState {
                metrics: Arc::clone(&metrics_for_route),
                streams: events_state.stream_limiter(),
                store: store_for_metrics,
                read_pool: read_pool_for_metrics,
                stats: crate::service::tick::tick_stats(),
            },
            axum::routing::any_service(service),
            Some(axum::routing::any_service(json_service)),
            hook_state,
            auth_state,
            pair_state,
            // The stream ends itself when the server stops, so an attached
            // client never holds the graceful drain open.
            events_state,
            // The SAME registry `SshClient` routes agent hosts through, so a
            // connection registered here is the one `AgentTransport` dispatches
            // to. `None` on an SSH-only client (the desktop): `/agent` then
            // answers 503 rather than upgrading a socket nothing would read.
            crate::agent::ws::AgentWsState::new(agent_registry.map(|r| (r, agents_store))),
            report_route::ReportState::new(reports_store).with_ssh(reports_ssh),
        );

        let scheme = if tls.is_some() { "https" } else { "http" };
        tracing::info!("[mcp] control API listening on {scheme}://{addr}/mcp");
        // `conn::serve` puts the peer address in each request's extensions
        // (`ConnectInfo`), which is what `/pair` keys its per-address attempt
        // budget on, and bounds slow and surplus connections.
        match tls {
            None => {
                conn::serve(
                    conn::DeadPeerBound(listener),
                    app,
                    serve_shutdown,
                    conn::Limits::default(),
                )
                .await
            }
            Some(acceptor) => match listener::TlsListener::spawn(listener, acceptor) {
                Err(e) => {
                    tracing::error!(error = %e, "[mcp] could not take over the listener");
                    return;
                }
                Ok(tls_listener) => {
                    conn::serve(tls_listener, app, serve_shutdown, conn::Limits::default()).await
                }
            },
        }
        tracing::info!("[mcp] control API stopped");
    });

    Ok((shutdown, serve_task))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pairing code for these tests: the hub's own owner's device, bound
    /// to no org, with the production default lifetime. Multi-user M1 made
    /// `mint` take a `MintRequest`, and spelling the struct at every call
    /// site here would bury what each test is actually about.
    /// The personal owner of a fresh store (migration 098 inserts it
    /// first); the route test checks that it is.
    const OWNER: i64 = 1;

    fn mint_req<'a>(name: &'a str, mode: &'a str, trusted: bool) -> pairing::MintRequest<'a> {
        pairing::MintRequest {
            name,
            mode,
            trusted,
            org_id: None,
            person: Some("owner"),
            ttl: std::time::Duration::from_secs(600),
            minter: pairing::Minter {
                person: Some(OWNER),
                device: None,
                via: "test",
                fenced_org: None,
            },
        }
    }

    #[test]
    fn generated_token_is_64_hex_chars_and_unique() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 64, "256-bit token = 64 hex chars");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "tokens must be drawn fresh each call");
    }

    #[test]
    fn query_token_extracts_only_the_token_param() {
        assert_eq!(query_token(Some("token=abc")), Some("abc"));
        assert_eq!(query_token(Some("x=1&token=abc&y=2")), Some("abc"));
        assert_eq!(query_token(Some("token=")), None);
        assert_eq!(query_token(Some("tok=abc")), None);
        assert_eq!(query_token(None), None);
    }

    /// Regression + Track B: the real routing shape must (a) accept requests on
    /// `/mcp` (the previous `nest_service("/")` panicked at construction in
    /// axum 0.8 — listener bound, nothing served), (b) gate `/mcp` on the
    /// bearer token, and (c) gate `/hook` behind the SAME origin/bearer layer,
    /// accepting a per-host token in the header (and, transitionally, the
    /// master token as `?token=`), rejecting everything else.
    #[tokio::test]
    async fn mcp_and_hook_routes_serve_behind_shared_auth() {
        use axum::routing::any;
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        {
            let s = store.lock().unwrap();
            s.upsert_host("mefistos").unwrap();
            s.upsert_host_token("mefistos", "host-tok").unwrap();
            s.insert_client_token("phone", &auth::sha256_hex("client-tok"), "full")
                .unwrap();
            s.insert_client_token("old", &auth::sha256_hex("revoked-tok"), "full")
                .unwrap();
            // A named Control API token (G2.8): /mcp only.
            s.insert_control_token(&crate::store::NewControlToken {
                name: "script",
                token_sha256: &auth::sha256_hex("flt_live_script"),
                scope: crate::store::ApiScope::Act,
                hosts: None,
                expires_at: None,
                created_by_person: None,
                created_by_device: None,
            })
            .unwrap();
            s.revoke_client_token("old").unwrap();
        }
        let hook_state = hooks::HookState {
            store: Arc::clone(&store),
            ssh: Arc::new(SshClient::new()),
        };
        let auth_state = AuthState {
            master: Arc::new("s3cret".to_string()),
            store: Arc::clone(&store),
            allowed_hosts: Arc::new(vec![]),
            tokens: None,
            rate: Arc::new(RateLimiter::new()),
        };
        // The pairing registry the test mints into and `/pair` redeems from.
        let pairings = Arc::new(pairing::PendingPairings::new());
        let mut pair_state = pairing::PairState::new(
            Arc::clone(&store),
            Arc::clone(&pairings),
            Arc::new(RateLimiter::new()),
            "https://fleet.example.com".to_string(),
        );
        // Every request below comes from 127.0.0.1, so the production
        // one-attempt-per-6s budget would refuse the second one. The budget
        // gets its own app at the end of this test.
        pair_state.attempt_interval = std::time::Duration::ZERO;
        pair_state.global_limit = usize::MAX;
        let app = build_app(
            metrics::MetricsState {
                metrics: Arc::new(metrics::Metrics::new()),
                streams: guard::LongPollLimiter::new(guard::MAX_LONG_POLLS_PER_CALLER),
                store: Arc::clone(&store),
                read_pool: None,
                stats: crate::service::tick::tick_stats(),
            },
            any(|| async { "MCP_OK" }),
            None,
            hook_state,
            auth_state,
            pair_state,
            EventsState::disabled(),
            crate::agent::ws::AgentWsState::disabled(),
            report_route::ReportState::new(Arc::clone(&store)),
        );

        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        async fn round_trip(addr: std::net::SocketAddr, req: &str) -> String {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), async {
                let mut tmp = [0u8; 4096];
                loop {
                    match s.read(&mut tmp).await {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        Err(_) => break,
                    }
                }
            })
            .await;
            String::from_utf8_lossy(&buf).into_owned()
        }

        let post = |path: &str, auth: Option<&str>, origin: Option<&str>, body: &str| {
            let mut h = format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: application/json, \
                 text/event-stream\r\nContent-Type: application/json\r\nContent-Length: \
                 {}\r\nConnection: close\r\n",
                body.len()
            );
            if let Some(a) = auth {
                h.push_str(&format!("Authorization: Bearer {a}\r\n"));
            }
            if let Some(o) = origin {
                h.push_str(&format!("Origin: {o}\r\n"));
            }
            h.push_str("\r\n");
            h.push_str(body);
            h
        };

        // `/healthz` is the ONE route outside the auth layer: no bearer token,
        // and a Host nobody allowlisted still gets the liveness body.
        let health = round_trip(
            addr,
            "GET /healthz HTTP/1.1\r\nHost: evil.example.com\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            health.contains("200 OK"),
            "expected 200 on /healthz without a token:\n{health}"
        );
        assert!(
            health.ends_with("fleet-hub ok\n"),
            "expected the exact liveness body:\n{health}"
        );
        assert!(
            health
                .to_ascii_lowercase()
                .contains("text/plain; charset=utf-8"),
            "expected a text/plain content type:\n{health}"
        );
        // Nothing about this host, version or store leaks through it.
        assert!(
            !health.contains(env!("CARGO_PKG_VERSION")),
            "the liveness body must reveal no version:\n{health}"
        );
        // Only GET: anything else is a 405 from axum's method router.
        let health_post = round_trip(addr, &post("/healthz", None, None, "{}")).await;
        assert!(
            health_post.contains("405"),
            "expected 405 for POST /healthz:\n{health_post}"
        );

        // ---- `/pair`: the other unauthenticated route ----
        // Pull `"<key>":"<value>"` out of a raw HTTP response.
        fn json_field(resp: &str, key: &str) -> String {
            let needle = format!("\"{key}\":\"");
            let at = resp
                .find(&needle)
                .unwrap_or_else(|| panic!("no {key} in:\n{resp}"))
                + needle.len();
            let rest = &resp[at..];
            rest[..rest.find('"').expect("closing quote")].to_string()
        }
        // Everything after the header block.
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }
        let pair_req = |code: &str, host: &str| {
            let body = format!("{{\"code\":\"{code}\"}}");
            format!(
                "POST /pair HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };

        // A minted code is redeemed with NO Authorization header and from a
        // Host nobody allowlisted — a phone that scanned a QR knows neither.
        let minted = pairings.mint(mint_req("kiosk", "readonly", false));
        let paired = round_trip(addr, &pair_req(&minted.code, "phone.invalid")).await;
        assert!(
            paired.contains("200 OK"),
            "expected 200 on /pair with a minted code:\n{paired}"
        );
        let paired_token = json_field(&paired, "token");
        assert_eq!(paired_token.len(), 64, "a 256-bit token:\n{paired}");
        assert!(
            paired_token
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "the token must be LOWERCASE hex — the stored digest is, and an \
             uppercase one would never match:\n{paired}"
        );
        // The one response that ever carries the plaintext token must not be
        // written to a proxy or browser cache.
        assert!(
            paired
                .to_ascii_lowercase()
                .contains("cache-control: no-store"),
            "the token response must be no-store:\n{paired}"
        );
        assert_eq!(json_field(&paired, "name"), "kiosk");
        assert_eq!(json_field(&paired, "mode"), "readonly");
        assert_eq!(json_field(&paired, "hub"), "https://fleet.example.com");
        assert!(
            body_of(&paired).contains("\"trusted\":false"),
            "a plain pairing lands untrusted:\n{paired}"
        );
        // The code never comes back in the answer.
        assert!(
            !paired.contains(&minted.code),
            "the pairing code must not be echoed:\n{paired}"
        );
        // A code minted `--trusted` lands a trusted row: the grant rides on
        // the code, not on anything the phone sends.
        let vouched = pairings.mint(mint_req("desk", "full", true));
        let paired_desk = round_trip(addr, &pair_req(&vouched.code, "phone.invalid")).await;
        assert!(paired_desk.contains("200 OK"), "{paired_desk}");
        assert!(
            body_of(&paired_desk).contains("\"trusted\":true"),
            "{paired_desk}"
        );
        {
            let s = store.lock().unwrap();
            let rows = s.active_client_tokens().unwrap();
            let desk = rows.iter().find(|r| r.name == "desk").expect("desk row");
            assert!(desk.trusted_at.is_some(), "the row is trusted");
            let kiosk = rows.iter().find(|r| r.name == "kiosk").expect("kiosk row");
            assert!(kiosk.trusted_at.is_none(), "the plain pairing is not");
            // Multi-user M1: both pairings named the hub's own owner, and
            // both rows came out bound to it.
            let owner = s.personal_owner_id().unwrap().expect("096 mints one");
            assert_eq!(desk.person_id, Some(owner));
            assert_eq!(kiosk.person_id, Some(owner));
            // Identity sub-project 1: the trust went to the PERSON, after
            // the binding; `trusted_at` above is only its mirror.
            assert!(s
                .people_with_realm_role(crate::store::ROLE_FLEET_TRUSTED)
                .unwrap()
                .contains(&owner));
        }

        // A code minted for a person this hub has never heard of: the
        // `people` row is created at REDEMPTION, not at mint, so a code that
        // is minted and never walked to the phone leaves nothing behind.
        let colleague = pairings.mint(pairing::MintRequest {
            person: Some("ada"),
            ..mint_req("ada-laptop", "full", false)
        });
        let _abandoned = pairings.mint(pairing::MintRequest {
            person: Some("never-redeemed"),
            ..mint_req("ghost", "full", false)
        });
        assert!(
            store
                .lock()
                .unwrap()
                .get_person_by_name("ada")
                .unwrap()
                .is_none(),
            "minting a code must not create a person"
        );
        let paired_ada = round_trip(addr, &pair_req(&colleague.code, "phone.invalid")).await;
        assert!(paired_ada.contains("200 OK"), "{paired_ada}");
        {
            let s = store.lock().unwrap();
            let ada = s
                .get_person_by_name("ada")
                .unwrap()
                .expect("redemption created the person");
            assert!(!ada.is_personal_owner, "a colleague is not the hub's owner");
            let row = s
                .active_client_tokens()
                .unwrap()
                .into_iter()
                .find(|r| r.name == "ada-laptop")
                .expect("ada-laptop row");
            assert_eq!(row.person_id, Some(ada.id));
            assert!(
                s.get_person_by_name("never-redeemed").unwrap().is_none(),
                "an abandoned code must leave no orphan person"
            );
        }

        // A bind that fails after the insert (the org was removed while the
        // code waited) rolls the whole redemption back: no live, unbound row
        // that nobody holds the token for, and the name stays free.
        let doomed_org = store
            .lock()
            .unwrap()
            .add_org("doomed", None, false)
            .unwrap()
            .id;
        let orphaned = pairings.mint(pairing::MintRequest {
            org_id: Some(doomed_org),
            ..mint_req("orphan", "full", false)
        });
        assert!(store.lock().unwrap().remove_org(doomed_org).unwrap());
        let failed = round_trip(addr, &pair_req(&orphaned.code, "phone.invalid")).await;
        assert!(failed.contains("500"), "{failed}");
        assert!(
            !store
                .lock()
                .unwrap()
                .active_client_tokens()
                .unwrap()
                .iter()
                .any(|r| r.name == "orphan"),
            "a failed redemption must leave no client row"
        );
        let retry = pairings.mint(mint_req("orphan", "full", false));
        let retried = round_trip(addr, &pair_req(&retry.code, "phone.invalid")).await;
        assert!(
            retried.contains("200 OK"),
            "the name stays free:\n{retried}"
        );

        // Identity sub-project 1: each redemption's writes are admin events,
        // in its own transaction — the rolled-back one left none, the
        // retried one left exactly its `pair`.
        {
            let s = store.lock().unwrap();
            let ev = s
                .admin_events(&crate::store::AdminEventQuery {
                    limit: 50,
                    ..Default::default()
                })
                .unwrap();
            let of = |device: &str| -> Vec<(String, String)> {
                let mut v: Vec<(String, String)> = ev
                    .iter()
                    .filter(|e| e.resource_id == device || e.representation["name"] == device)
                    .map(|e| (e.action.clone(), e.resource_type.clone()))
                    .collect();
                v.sort();
                v
            };
            let pair = ("pair".to_string(), "device".to_string());
            assert_eq!(of("kiosk"), std::slice::from_ref(&pair));
            assert_eq!(
                of("desk"),
                [pair.clone(), ("set_client_trust".into(), "device".into())]
            );
            assert_eq!(
                of("orphan"),
                std::slice::from_ref(&pair),
                "the failed attempt left none"
            );
            let ada = s.get_person_by_name("ada").unwrap().unwrap();
            let laptop = s
                .active_client_tokens()
                .unwrap()
                .into_iter()
                .find(|r| r.name == "ada-laptop")
                .unwrap();
            let provision = ev
                .iter()
                .find(|e| e.action == "provision")
                .expect("the new person is an event");
            assert_eq!(provision.resource_id, ada.id.to_string());
            assert_eq!(provision.actor_device, Some(laptop.id));
            let paired = ev
                .iter()
                .find(|e| e.action == "pair" && e.resource_id == "ada-laptop")
                .unwrap();
            assert_eq!(
                paired.actor_person,
                Some(ada.id),
                "the device is its own actor"
            );
            assert_eq!(paired.actor_device, Some(laptop.id));
            assert_eq!(paired.representation["minted_by_person"], OWNER);
            assert_eq!(paired.representation["minted_via"], "test");
            assert!(
                ev.iter().all(|e| e.representation.get("token").is_none()
                    && e.representation.get("code").is_none()),
                "{ev:?}"
            );
        }

        // TASK-264: a trusted code an org admin minted is re-checked against
        // the org at REDEEM. Between mint and redeem bob gains a device in
        // another org, so the redeem is refused and rolls back whole. (A membership of
        // `other` is what makes the device read as outside `acme`: a lone
        // membership would pull every device of bob's into it.)
        let (acme, other, bob) = {
            let s = store.lock().unwrap();
            let acme = s.add_org("acme", None, false).unwrap().id;
            let other = s.add_org("other-org", None, false).unwrap().id;
            let bob = s.create_person("bob", None).unwrap().id;
            s.set_org_member(acme, bob, "member", None).unwrap();
            (acme, other, bob)
        };
        let fenced = pairings.mint(pairing::MintRequest {
            person: Some("bob"),
            org_id: Some(acme),
            minter: pairing::Minter {
                fenced_org: Some(acme),
                ..mint_req("x", "full", true).minter
            },
            ..mint_req("bob-phone", "full", true)
        });
        {
            let s = store.lock().unwrap();
            s.insert_client_token("bob-other", &"c".repeat(64), "full")
                .unwrap();
            s.set_client_person("bob-other", Some(bob)).unwrap();
            s.set_client_org("bob-other", Some(other)).unwrap();
            s.set_org_member(other, bob, "member", None).unwrap();
        }
        let refused = round_trip(addr, &pair_req(&fenced.code, "phone.invalid")).await;
        assert!(refused.contains("403"), "{refused}");
        // Refused by the first-device rule now (review w88-1), before the
        // trust fence is asked.
        assert!(
            body_of(&refused).contains("already has a device"),
            "{refused}"
        );
        assert!(!refused.contains("\"token\""), "{refused}");
        {
            let s = store.lock().unwrap();
            assert!(
                !s.list_client_tokens(true)
                    .unwrap()
                    .iter()
                    .any(|r| r.name == "bob-phone"),
                "the refused redeem rolled the client row back"
            );
            let ev = s
                .admin_events(&crate::store::AdminEventQuery {
                    limit: 200,
                    ..Default::default()
                })
                .unwrap();
            assert!(
                !ev.iter()
                    .any(|e| e.resource_id == "bob-phone" && e.action != "pair_refused"),
                "no pair event for the refused redeem"
            );
        }
        // The same mint by a fleet authority (no fence) redeems trusted.
        let unfenced = pairings.mint(pairing::MintRequest {
            person: Some("bob"),
            org_id: Some(acme),
            ..mint_req("bob-phone", "full", true)
        });
        let ok = round_trip(addr, &pair_req(&unfenced.code, "phone.invalid")).await;
        assert!(ok.contains("200 OK"), "{ok}");
        assert!(body_of(&ok).contains("\"trusted\":true"), "{ok}");

        // w18-1: a code outlives neither the device nor the admin that
        // minted it. The device is revoked (the person disabled) in the
        // store only, as `fleet-hub client revoke` does from another process.
        let (minting_device, eve) = {
            let s = store.lock().unwrap();
            let d = s
                .insert_client_token("owner-laptop", &"d".repeat(64), "full")
                .unwrap()
                .id;
            let eve = s.create_person("eve", None).unwrap().id;
            (d, eve)
        };
        let by_device = pairings.mint(pairing::MintRequest {
            minter: pairing::Minter {
                device: Some(minting_device),
                via: "org_admin",
                ..mint_req("x", "full", true).minter
            },
            ..mint_req("after-revoke", "full", true)
        });
        // Eve is not a fleet admin (any more): her unfenced code is void.
        let by_demoted = pairings.mint(pairing::MintRequest {
            person: Some("tmp"),
            minter: pairing::Minter {
                person: Some(eve),
                via: "org_admin",
                ..mint_req("x", "full", false).minter
            },
            ..mint_req("after-demote", "full", false)
        });
        let by_disabled = pairings.mint(pairing::MintRequest {
            person: Some("eve"),
            minter: pairing::Minter {
                person: Some(eve),
                via: "oidc",
                ..mint_req("x", "full", false).minter
            },
            ..mint_req("after-disable", "full", false)
        });
        {
            let s = store.lock().unwrap();
            s.revoke_client_token("owner-laptop").unwrap();
            s.disable_person(eve).unwrap();
        }
        for (code, name) in [
            (&by_device.code, "after-revoke"),
            (&by_demoted.code, "after-demote"),
            (&by_disabled.code, "after-disable"),
        ] {
            let refused = round_trip(addr, &pair_req(code, "phone.invalid")).await;
            assert!(refused.contains("403"), "{name}: {refused}");
            assert!(
                body_of(&refused).contains("since this code was minted"),
                "{name}: {refused}"
            );
            assert!(!refused.contains("\"token\""), "{name}: {refused}");
            let s = store.lock().unwrap();
            assert!(
                !s.list_client_tokens(true)
                    .unwrap()
                    .iter()
                    .any(|r| r.name == name),
                "{name}: no row for a refused redeem"
            );
        }

        // w02-4: a code minted through org_admin outlives neither the
        // minter's trust nor a demotion of the minting device.
        let (desk, trusted_role) = {
            use crate::store::{Principal, RoleRef, ROLE_FLEET_TRUSTED};
            let s = store.lock().unwrap();
            let d = s
                .insert_client_token("owner-desk", &"f".repeat(64), "full")
                .unwrap()
                .id;
            s.set_client_person("owner-desk", Some(OWNER)).unwrap();
            let role = s
                .role(RoleRef::Realm(ROLE_FLEET_TRUSTED))
                .unwrap()
                .unwrap()
                .id;
            s.map_role(Principal::Person(OWNER), role).unwrap();
            (d, role)
        };
        let by_desk = |name: &'static str| {
            pairings.mint(pairing::MintRequest {
                minter: pairing::Minter {
                    device: Some(desk),
                    via: "org_admin",
                    ..mint_req("x", "full", true).minter
                },
                ..mint_req(name, "full", true)
            })
        };
        let kept = by_desk("while-trusted");
        let untrusted = by_desk("after-untrust");
        let ok = round_trip(addr, &pair_req(&kept.code, "phone.invalid")).await;
        assert!(ok.contains("200 OK"), "{ok}");
        store
            .lock()
            .unwrap()
            .unmap_role(crate::store::Principal::Person(OWNER), trusted_role)
            .unwrap();
        let refused = round_trip(addr, &pair_req(&untrusted.code, "phone.invalid")).await;
        assert!(refused.contains("403"), "{refused}");
        assert!(
            body_of(&refused).contains("stopped being trusted"),
            "{refused}"
        );

        // Review r5-01-6: the three outcomes of the redeem-time check on a
        // code a person minted under fleet authority. Ada is a fleet admin
        // and not the owner; erin gains a device between mint and redeem.
        let ada = {
            use crate::store::{Principal, RoleRef, ROLE_FLEET_ADMIN};
            let s = store.lock().unwrap();
            assert_eq!(s.personal_owner_id().unwrap(), Some(OWNER));
            let ada = s.create_person("zoe", None).unwrap().id;
            let fa = s
                .role(RoleRef::Realm(ROLE_FLEET_ADMIN))
                .unwrap()
                .unwrap()
                .id;
            s.map_role(Principal::Person(ada), fa).unwrap();
            ada
        };
        let by_ada = pairing::Minter {
            person: Some(ada),
            ..mint_req("x", "full", false).minter
        };
        let for_erin = pairings.mint(pairing::MintRequest {
            person: Some("finn"),
            minter: by_ada,
            ..mint_req("finn-from-zoe", "full", false)
        });
        {
            let s = store.lock().unwrap();
            let erin = s.create_person("finn", None).unwrap().id;
            s.insert_client_token("finn-own", &"e".repeat(64), "full")
                .unwrap();
            s.set_client_person("finn-own", Some(erin)).unwrap();
        }
        let refused = round_trip(addr, &pair_req(&for_erin.code, "phone.invalid")).await;
        assert!(refused.contains("403"), "{refused}");
        assert!(
            body_of(&refused).contains("already has a device"),
            "{refused}"
        );
        assert!(!refused.contains("\"token\""), "{refused}");
        assert!(
            !store
                .lock()
                .unwrap()
                .list_client_tokens(true)
                .unwrap()
                .iter()
                .any(|r| r.name == "finn-from-zoe"),
            "the refused redeem left no client row"
        );
        // The owner's code for the same person binds.
        let by_owner = pairings.mint(pairing::MintRequest {
            person: Some("finn"),
            ..mint_req("finn-from-owner", "full", false)
        });
        let ok = round_trip(addr, &pair_req(&by_owner.code, "phone.invalid")).await;
        assert!(ok.contains("200 OK"), "{ok}");
        // So does Ada's code for her own next device.
        let own = pairings.mint(pairing::MintRequest {
            person: Some("zoe"),
            minter: by_ada,
            ..mint_req("zoe-second", "full", false)
        });
        let ok = round_trip(addr, &pair_req(&own.code, "phone.invalid")).await;
        assert!(ok.contains("200 OK"), "{ok}");

        // The fence is not over-strict: carol's devices and live memberships
        // are all inside acme, so a fenced trusted code redeems trusted.
        {
            let s = store.lock().unwrap();
            let carol = s.create_person("carol", None).unwrap().id;
            s.set_org_member(acme, carol, "member", None).unwrap();
        }
        let fenced_ok = pairings.mint(pairing::MintRequest {
            person: Some("carol"),
            org_id: Some(acme),
            minter: pairing::Minter {
                fenced_org: Some(acme),
                ..mint_req("x", "full", true).minter
            },
            ..mint_req("carol-phone", "full", true)
        });
        let passed = round_trip(addr, &pair_req(&fenced_ok.code, "phone.invalid")).await;
        assert!(passed.contains("200 OK"), "{passed}");
        assert!(body_of(&passed).contains("\"trusted\":true"), "{passed}");
        {
            let s = store.lock().unwrap();
            assert!(
                s.active_client_tokens()
                    .unwrap()
                    .iter()
                    .any(|r| r.name == "carol-phone"),
                "the fenced redeem stored its row"
            );
            let ev = s
                .admin_events(&crate::store::AdminEventQuery {
                    limit: 300,
                    ..Default::default()
                })
                .unwrap();
            let pairs = ev
                .iter()
                .filter(|e| e.action == "pair" && e.resource_id == "carol-phone")
                .count();
            assert_eq!(pairs, 1, "exactly one pair event");
        }

        // The person left the org between the fenced mint and the redeem:
        // refused, no row, no `pair` event.
        let dave = {
            let s = store.lock().unwrap();
            let dave = s.create_person("dave", None).unwrap().id;
            s.set_org_member(acme, dave, "member", None).unwrap();
            dave
        };
        let left = pairings.mint(pairing::MintRequest {
            person: Some("dave"),
            org_id: Some(acme),
            minter: pairing::Minter {
                fenced_org: Some(acme),
                ..mint_req("x", "full", true).minter
            },
            ..mint_req("dave-phone", "full", true)
        });
        store.lock().unwrap().remove_org_member(acme, dave).unwrap();
        let gone = round_trip(addr, &pair_req(&left.code, "phone.invalid")).await;
        assert!(gone.contains("403"), "{gone}");
        assert!(body_of(&gone).contains("not a member"), "{gone}");
        {
            let s = store.lock().unwrap();
            assert!(
                !s.list_client_tokens(true)
                    .unwrap()
                    .iter()
                    .any(|r| r.name == "dave-phone"),
                "the refused redeem left no row"
            );
            let ev = s
                .admin_events(&crate::store::AdminEventQuery {
                    limit: 400,
                    ..Default::default()
                })
                .unwrap();
            assert!(
                !ev.iter()
                    .any(|e| e.resource_id == "dave-phone" && e.action != "pair_refused"),
                "no pair event for the refused redeem"
            );
        }

        // Review w88-1: two codes an org admin minted back to back for one
        // new member both passed the mint check. The first redeem is the
        // member's first device; the second is refused, so no other device
        // IS them.
        {
            let s = store.lock().unwrap();
            let jana = s.create_person("jana", None).unwrap().id;
            s.set_org_member(acme, jana, "member", None).unwrap();
        }
        let twice = |device: &'static str| {
            pairings.mint(pairing::MintRequest {
                person: Some("jana"),
                org_id: Some(acme),
                minter: pairing::Minter {
                    fenced_org: Some(acme),
                    ..mint_req("x", "full", false).minter
                },
                ..mint_req(device, "full", false)
            })
        };
        let (first, second) = (twice("jana-phone"), twice("x-tablet"));
        let ok = round_trip(addr, &pair_req(&first.code, "phone.invalid")).await;
        assert!(ok.contains("200 OK"), "{ok}");
        let again = round_trip(addr, &pair_req(&second.code, "phone.invalid")).await;
        assert!(again.contains("403"), "{again}");
        assert!(body_of(&again).contains("already has a device"), "{again}");

        // Review R6: a code minted for a live person, who is disabled before
        // the redeem, is refused: no device, no new person of that name,
        // and the attempt is an admin event. A trusted fleet-authority code
        // too.
        let erin = store
            .lock()
            .unwrap()
            .create_person("erin", None)
            .unwrap()
            .id;
        let for_erin = pairings.mint_for(
            pairing::MintRequest {
                person: Some("erin"),
                ..mint_req("erin-laptop", "full", true)
            },
            Some(erin),
        );
        store.lock().unwrap().disable_person(erin).unwrap();
        let refused = round_trip(addr, &pair_req(&for_erin.code, "phone.invalid")).await;
        assert!(refused.contains("403"), "{refused}");
        assert!(body_of(&refused).contains("disabled"), "{refused}");
        {
            let s = store.lock().unwrap();
            assert!(!s
                .list_client_tokens(true)
                .unwrap()
                .iter()
                .any(|r| r.name == "erin-laptop"));
            assert!(
                s.get_person_by_name("erin").unwrap().is_none(),
                "no new live erin"
            );
            let ev = s
                .admin_events(&crate::store::AdminEventQuery {
                    limit: 400,
                    ..Default::default()
                })
                .unwrap();
            assert!(ev
                .iter()
                .any(|e| e.action == "pair_refused" && e.resource_id == "erin-laptop"));
            assert!(!ev
                .iter()
                .any(|e| e.action == "pair" && e.resource_id == "erin-laptop"));
        }

        // A camera scan opens `GET /pair`, which must explain what to do
        // rather than answer 405. No secret is in it: the code lives in the
        // URL fragment, which a browser never sends.
        let page = round_trip(
            addr,
            "GET /pair HTTP/1.1\r\nHost: phone.invalid\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            page.contains("200 OK"),
            "expected 200 on GET /pair:\n{page}"
        );
        assert!(
            page.to_ascii_lowercase().contains("text/html"),
            "GET /pair must answer HTML:\n{page}"
        );
        assert!(
            !page.to_ascii_lowercase().contains("<script"),
            "the pairing page must carry no JavaScript:\n{page}"
        );

        // Used, never-minted and expired are one and the same answer.
        let reused = round_trip(addr, &pair_req(&minted.code, "127.0.0.1")).await;
        let unknown = round_trip(addr, &pair_req("ZZZZZZZZ", "127.0.0.1")).await;
        let stale = pairings.mint(pairing::MintRequest {
            ttl: std::time::Duration::from_millis(1),
            ..mint_req("late", "full", false)
        });
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let expired = round_trip(addr, &pair_req(&stale.code, "127.0.0.1")).await;
        for (what, resp) in [
            ("a used code", &reused),
            ("an unknown code", &unknown),
            ("an expired code", &expired),
        ] {
            assert!(resp.contains("404"), "expected 404 for {what}:\n{resp}");
        }
        assert_eq!(
            body_of(&reused),
            r#"{"error":"invalid code"}"#,
            "the refusal body must carry no detail:\n{reused}"
        );
        assert_eq!(
            body_of(&unknown),
            body_of(&reused),
            "an unknown code must be indistinguishable from a used one"
        );
        assert_eq!(
            body_of(&expired),
            body_of(&reused),
            "an expired code must be indistinguishable from a used one"
        );

        // The token `/pair` handed out actually authenticates `/mcp`.
        let as_client = round_trip(addr, &post("/mcp", Some(&paired_token), None, "{}")).await;
        assert!(
            as_client.contains("200 OK"),
            "the paired token must authorize /mcp:\n{as_client}"
        );
        // A garbage body is a 400, not a 500 and not a hint about codes.
        let junk = "POST /pair HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
                    Content-Length: 5\r\nConnection: close\r\n\r\nnope!";
        let junk_resp = round_trip(addr, junk).await;
        assert!(
            junk_resp.contains("400"),
            "expected 400 for a malformed /pair body:\n{junk_resp}"
        );

        // Valid master token reaches the mounted service (proves /mcp routes, no panic).
        let ok = round_trip(addr, &post("/mcp", Some("s3cret"), None, "{}")).await;
        assert!(ok.contains("200 OK"), "expected 200 on /mcp, got:\n{ok}");
        assert!(
            ok.contains("MCP_OK"),
            "request did not reach service:\n{ok}"
        );

        // A per-host token is accepted on /mcp too.
        let host_ok = round_trip(addr, &post("/mcp", Some("host-tok"), None, "{}")).await;
        assert!(
            host_ok.contains("200 OK"),
            "host token must pass:\n{host_ok}"
        );

        // Missing/wrong token is rejected with 401 — not a dropped connection.
        let unauth = round_trip(addr, &post("/mcp", None, None, "{}")).await;
        assert!(
            unauth.contains("401"),
            "expected 401 without token, got:\n{unauth}"
        );
        auth_bucket_refilled().await;
        let wrong = round_trip(addr, &post("/mcp", Some("nope"), None, "{}")).await;
        assert!(
            wrong.contains("401"),
            "expected 401 with wrong token:\n{wrong}"
        );

        // /hook is now behind the same layer: no token → 401.
        let stop = r#"{"hook_event_name":"Stop","session_id":"no-such"}"#;
        let hook_unauth = round_trip(addr, &post("/hook", None, None, stop)).await;
        assert!(
            hook_unauth.contains("401"),
            "expected 401 on /hook without token:\n{hook_unauth}"
        );
        // Header bearer with a per-host token → handled (204, unknown session is a no-op).
        let hook_ok = round_trip(addr, &post("/hook", Some("host-tok"), None, stop)).await;
        assert!(
            hook_ok.contains("204"),
            "expected 204 on /hook with host token:\n{hook_ok}"
        );
        // The hook-only token derived from it (review w10-5) posts a hook…
        let derived = auth::hook_token("host-tok");
        let hook_derived = round_trip(addr, &post("/hook", Some(&derived), None, stop)).await;
        assert!(
            hook_derived.contains("204"),
            "expected 204 on /hook with the hook-only token:\n{hook_derived}"
        );
        // …and is good for nothing else: not /mcp…
        let mcp_derived = round_trip(addr, &post("/mcp", Some(&derived), None, "{}")).await;
        assert!(
            mcp_derived.contains("401"),
            "the hook-only token must not reach /mcp:\n{mcp_derived}"
        );
        // …nor the host recorder's voice capture, which has a bearer of its
        // own (review w01-3): a hook token read off the relay port opens no
        // microphone…
        let capture = |bearer: &str| {
            format!(
                "GET /voice/capture?tmux=x HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Authorization: Bearer {bearer}\r\nConnection: close\r\n\r\n"
            )
        };
        let voice_hook = round_trip(addr, &capture(&derived)).await;
        assert!(
            voice_hook.contains("401"),
            "the hook-only token must not reach /voice/capture:\n{voice_hook}"
        );
        // …while the voice token reaches the handler (voice is off here)…
        let voice = auth::voice_token("host-tok");
        let voice_ok = round_trip(addr, &capture(&voice)).await;
        assert!(
            !voice_ok.contains("401") && voice_ok.contains("voice relay is off"),
            "the voice token must reach /voice/capture:\n{voice_ok}"
        );
        // …and posts no hook.
        let hook_voice = round_trip(addr, &post("/hook", Some(&voice), None, stop)).await;
        assert!(
            hook_voice.contains("401"),
            "the voice token must not reach /hook:\n{hook_voice}"
        );
        // …and one derived from a token the hub does not hold is nobody.
        let stranger = auth::hook_token("not-a-host-tok");
        let hook_stranger = round_trip(addr, &post("/hook", Some(&stranger), None, stop)).await;
        assert!(
            hook_stranger.contains("401"),
            "an unknown hook token must be refused:\n{hook_stranger}"
        );
        // Transitional `?token=` form with the master token still works…
        let hook_q = round_trip(addr, &post("/hook?token=s3cret", None, None, stop)).await;
        assert!(
            hook_q.contains("204"),
            "expected 204 on /hook?token=:\n{hook_q}"
        );
        // …but a per-host token is header-only, even on /hook…
        let hook_hq = round_trip(addr, &post("/hook?token=host-tok", None, None, stop)).await;
        assert!(
            hook_hq.contains("401"),
            "per-host token must not authorize via query:\n{hook_hq}"
        );
        // A paired client's token authorizes /mcp… (saying what it runs, as
        // every client does: update design §6.3)
        let with_client_header = post("/mcp", Some("client-tok"), None, "{}").replacen(
            "Connection: close\r\n",
            "Connection: close\r\nX-Fleet-Client: android/0.2.36 (linux-aarch64; contract 1-6)\r\n",
            1,
        );
        let client_ok = round_trip(addr, &with_client_header).await;
        assert!(
            client_ok.contains("200 OK"),
            "client token must pass on /mcp:\n{client_ok}"
        );
        // …and the `authorize` middleware's liveness touch actually reached
        // the store: the "phone" row's `last_seen_at` moved off its initial
        // `None`.
        {
            let s = store.lock().unwrap();
            let phone = s
                .list_client_tokens(true)
                .unwrap()
                .into_iter()
                .find(|c| c.name == "phone")
                .expect("phone client token row");
            assert!(
                phone.last_seen_at.is_some(),
                "authorize() must touch last_seen_at for a client request"
            );
            // …and recorded the version its X-Fleet-Client names.
            let seen = s
                .update_observed(&format!("client:{}", phone.id))
                .unwrap()
                .expect("X-Fleet-Client recorded as the client's observed build");
            assert_eq!(
                (seen.component.as_str(), seen.version.as_str()),
                ("android", "0.2.36")
            );
        }
        // …a revoked one never does (the store filters it out)…
        auth_bucket_refilled().await;
        let revoked = round_trip(addr, &post("/mcp", Some("revoked-tok"), None, "{}")).await;
        assert!(
            revoked.contains("401"),
            "a revoked client token must be refused:\n{revoked}"
        );
        // …and a client is refused on /hook, in the header form…
        let hook_client = round_trip(addr, &post("/hook", Some("client-tok"), None, stop)).await;
        assert!(
            hook_client.contains("403"),
            "a client must not report hook events:\n{hook_client}"
        );
        // …and in the legacy query form (master-token-only path).
        let hook_cq = round_trip(addr, &post("/hook?token=client-tok", None, None, stop)).await;
        assert!(
            hook_cq.contains("401"),
            "a client token must not authorize via query:\n{hook_cq}"
        );
        // …and /mcp never accepts a query token.
        auth_bucket_refilled().await;
        let mcp_q = round_trip(addr, &post("/mcp?token=s3cret", None, None, "{}")).await;
        assert!(
            mcp_q.contains("401"),
            "query token must not authorize /mcp:\n{mcp_q}"
        );
        // A named token reaches /mcp, and no other route: not /hook, whose
        // stop path hands out a session's queued messages, nor a stream that
        // would outlive its revoke.
        auth_bucket_refilled().await;
        let named = round_trip(addr, &post("/mcp", Some("flt_live_script"), None, "{}")).await;
        assert!(
            !named.contains("401") && !named.contains("403"),
            "a named token must authorize /mcp:\n{named}"
        );
        let named_hook =
            round_trip(addr, &post("/hook", Some("flt_live_script"), None, stop)).await;
        assert!(
            named_hook.contains("403"),
            "a named token must not report hook events:\n{named_hook}"
        );
        let named_events = round_trip(
            addr,
            "GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer flt_live_script\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            named_events.contains("403"),
            "a named token must not open the event stream:\n{named_events}"
        );
        // Origin/Host check applies to /hook (DNS-rebinding defense).
        let hook_rebind = round_trip(
            addr,
            &post("/hook", Some("host-tok"), Some("http://evil.com"), stop),
        )
        .await;
        assert!(
            hook_rebind.contains("403"),
            "expected 403 on cross-origin /hook:\n{hook_rebind}"
        );
        // A malformed worktree hook body is a 400, not a 500 / silent row.
        let bad = r#"{"hook_event_name":"PostToolUse","tool_name":"WorktreeCreate","tool_input":{"worktree_path":"../../etc"}}"#;
        let hook_bad = round_trip(addr, &post("/hook", Some("host-tok"), None, bad)).await;
        assert!(
            hook_bad.contains("400"),
            "expected 400 on invalid worktree_path:\n{hook_bad}"
        );

        // A second app with a non-empty allowlist: the allowlisted Host
        // passes, an unlisted one still gets 403.
        let hook_state2 = hooks::HookState {
            store: Arc::clone(&store),
            ssh: Arc::new(SshClient::new()),
        };
        let auth_state2 = AuthState {
            master: Arc::new("s3cret".to_string()),
            store: Arc::clone(&store),
            allowed_hosts: Arc::new(vec!["fleet.example.com".to_string()]),
            tokens: None,
            rate: Arc::new(RateLimiter::new()),
        };
        let app2 = build_app(
            metrics::MetricsState {
                metrics: Arc::new(metrics::Metrics::new()),
                streams: guard::LongPollLimiter::new(guard::MAX_LONG_POLLS_PER_CALLER),
                store: Arc::clone(&store),
                read_pool: None,
                stats: crate::service::tick::tick_stats(),
            },
            any(|| async { "MCP_OK" }),
            None,
            hook_state2,
            auth_state2,
            pairing::PairState::new(
                Arc::clone(&store),
                Arc::new(pairing::PendingPairings::new()),
                Arc::new(RateLimiter::new()),
                "https://fleet.example.com".to_string(),
            ),
            EventsState::disabled(),
            crate::agent::ws::AgentWsState::disabled(),
            report_route::ReportState::new(Arc::clone(&store)),
        );
        let listener2 = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener2, app2).await.unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let allowed_post =
            "POST /mcp HTTP/1.1\r\nHost: fleet.example.com\r\nAccept: application/json, \
             text/event-stream\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\
             Authorization: Bearer s3cret\r\nConnection: close\r\n\r\n{}";
        let allowed_resp = round_trip(addr2, allowed_post).await;
        assert!(
            allowed_resp.contains("200 OK"),
            "expected 200 for allowlisted Host:\n{allowed_resp}"
        );

        let other_post =
            "POST /mcp HTTP/1.1\r\nHost: other.example.com\r\nAccept: application/json, \
             text/event-stream\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\
             Authorization: Bearer s3cret\r\nConnection: close\r\n\r\n{}";
        let other_resp = round_trip(addr2, other_post).await;
        assert!(
            other_resp.contains("403"),
            "expected 403 for non-allowlisted Host:\n{other_resp}"
        );

        // A third app with the PRODUCTION attempt budget: guessing codes is
        // throttled per address, whether or not the code is any good. Served
        // with connect-info, which is what makes the peer address available
        // for the bucket key.
        let hook_state3 = hooks::HookState {
            store: Arc::clone(&store),
            ssh: Arc::new(SshClient::new()),
        };
        let auth_state3 = AuthState {
            master: Arc::new("s3cret".to_string()),
            store: Arc::clone(&store),
            allowed_hosts: Arc::new(vec![]),
            tokens: None,
            rate: Arc::new(RateLimiter::new()),
        };
        let limited_pairings = Arc::new(pairing::PendingPairings::new());
        let report_state3 = report_route::ReportState::new(Arc::clone(&store));
        let app3 = build_app(
            metrics::MetricsState {
                metrics: Arc::new(metrics::Metrics::new()),
                streams: guard::LongPollLimiter::new(guard::MAX_LONG_POLLS_PER_CALLER),
                store: Arc::clone(&store),
                read_pool: None,
                stats: crate::service::tick::tick_stats(),
            },
            any(|| async { "MCP_OK" }),
            None,
            hook_state3,
            auth_state3,
            {
                // The production per-address budget; a hub-wide one of two
                // attempts a second, so the test can spend it.
                let mut s = pairing::PairState::new(
                    store,
                    Arc::clone(&limited_pairings),
                    Arc::new(RateLimiter::new()),
                    "https://fleet.example.com".to_string(),
                );
                s.global_limit = 2;
                s.global_window = std::time::Duration::from_secs(1);
                s
            },
            EventsState::disabled(),
            crate::agent::ws::AgentWsState::disabled(),
            report_state3,
        );
        let listener3 = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr3 = listener3.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener3,
                app3.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let first = round_trip(addr3, &pair_req("ZZZZZZZZ", "127.0.0.1")).await;
        assert!(
            first.contains("404"),
            "the first guess is answered, not throttled:\n{first}"
        );
        // Guesses from other addresses — fresh forwarded hops behind the
        // believed loopback front end — each get their own per-address
        // budget, but share the hub-wide one: minting addresses buys no
        // extra guesses once it is spent.
        let forwarded = |xff: &str| {
            let body = r#"{"code":"YYYYYYYY"}"#;
            format!(
                "POST /pair HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Forwarded-For: {xff}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let second = round_trip(addr3, &forwarded("203.0.113.50")).await;
        assert!(
            second.contains("404"),
            "a burst inside the hub-wide budget is answered:\n{second}"
        );
        let minted_addr = round_trip(addr3, &forwarded("203.0.113.51")).await;
        assert!(
            minted_addr.contains("429"),
            "a new address past the hub-wide budget must be throttled:\n{minted_addr}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        // The refused attempt spent neither budget: once the window rolls,
        // the same address is answered at once.
        let later = round_trip(addr3, &forwarded("203.0.113.51")).await;
        assert!(
            later.contains("404"),
            "past the hub-wide window a new address is answered:\n{later}"
        );
        // Even a GOOD code is refused inside the window: the budget is spent
        // before the code is looked at.
        let good = limited_pairings.mint(mint_req("phone2", "full", false));
        let throttled = round_trip(addr3, &pair_req(&good.code, "127.0.0.1")).await;
        assert!(
            throttled.contains("429"),
            "expected 429 on the second attempt from one address:\n{throttled}"
        );
        assert!(
            throttled.to_ascii_lowercase().contains("retry-after:"),
            "a 429 must say when to come back:\n{throttled}"
        );
        // Throttled means untouched: the code is still good afterwards.
        assert!(
            limited_pairings.consume(&good.code).is_some(),
            "a throttled attempt must not spend the code"
        );
    }

    #[test]
    fn runtime_tracks_running_and_error_state() {
        let mut rt = McpRuntime::default();
        assert!(!rt.is_running());
        assert!(rt.last_error().is_none());

        rt.set_running(CancellationToken::new());
        assert!(rt.is_running());
        assert!(rt.last_error().is_none());

        rt.set_error("port in use".to_string());
        assert!(!rt.is_running(), "an error leaves the server stopped");
        assert_eq!(rt.last_error(), Some("port in use"));

        rt.set_running(CancellationToken::new());
        assert!(rt.last_error().is_none(), "a restart clears the error");

        rt.stop();
        assert!(!rt.is_running());
    }

    // ---- real service, in-process (stateless transport contract) ----

    /// Real `FleetTools` behind the real stateless service, bound on an
    /// ephemeral loopback port. Requests authenticate with the master token
    /// `s3cret`.
    async fn serve_real_tools() -> std::net::SocketAddr {
        serve_real_tools_with(vec![]).await
    }

    /// [`serve_real_tools`] with a fleet Host/Origin allowlist.
    async fn serve_real_tools_with(allowed_hosts: Vec<String>) -> std::net::SocketAddr {
        serve_real_tools_on(allowed_hosts).await.0
    }

    /// [`serve_real_tools_with`], handing back the store so a test can mint
    /// client tokens into it.
    async fn serve_real_tools_on(
        allowed_hosts: Vec<String>,
    ) -> (std::net::SocketAddr, Arc<Mutex<Store>>) {
        use std::net::Ipv4Addr;
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let served = Arc::clone(&store);
        let hook_state = hooks::HookState {
            store: Arc::clone(&store),
            ssh: Arc::new(SshClient::new()),
        };
        let auth_state = AuthState {
            master: Arc::new("s3cret".to_string()),
            store: Arc::clone(&store),
            allowed_hosts: Arc::new(allowed_hosts.clone()),
            tokens: None,
            rate: Arc::new(RateLimiter::new()),
        };
        let guards = McpGuards::new(Arc::new(|_: &guard::ConfirmRequest| {}));
        let pair_state = pairing::PairState::new(
            Arc::clone(&store),
            Arc::clone(&guards.pairings),
            Arc::clone(&guards.rate),
            "https://fleet.example.com".to_string(),
        );
        let report_state = report_route::ReportState::new(Arc::clone(&store));
        let tools = FleetTools::new(
            Arc::clone(&store),
            Arc::new(SshClient::new()),
            crate::cancel::CancellationRegistry::new(),
            Arc::new(crate::service::tunnel::TunnelSupervisor::new()),
            guards,
        );
        // Both mounts, because this harness is the only place a real tool
        // call crosses a real socket, and `/mcp/json` differs from `/mcp`
        // exactly in what comes back over one.
        let service = streamable_service(
            tools.clone(),
            CancellationToken::new(),
            &allowed_hosts,
            Framing::Sse,
        );
        let json_service = streamable_service(
            tools,
            CancellationToken::new(),
            &allowed_hosts,
            Framing::Json,
        );
        let app = build_app(
            metrics::MetricsState {
                metrics: Arc::new(metrics::Metrics::new()),
                streams: guard::LongPollLimiter::new(guard::MAX_LONG_POLLS_PER_CALLER),
                store: Arc::clone(&store),
                read_pool: None,
                stats: crate::service::tick::tick_stats(),
            },
            axum::routing::any_service(service),
            Some(axum::routing::any_service(json_service)),
            hook_state,
            auth_state,
            pair_state,
            EventsState::disabled(),
            crate::agent::ws::AgentWsState::disabled(),
            report_state,
        );
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        (addr, served)
    }

    /// One raw HTTP/1.1 exchange; reads until the server closes or 800 ms.
    /// A second bad bearer from one address inside [`AUTH_FAIL_INTERVAL`] is
    /// answered 429, not 401 (`tests_auth_limit`). A test that asserts the
    /// refusal itself — every request here comes from loopback, one bucket —
    /// waits the interval out before its next bad bearer.
    async fn auth_bucket_refilled() {
        tokio::time::sleep(AUTH_FAIL_INTERVAL + std::time::Duration::from_millis(50)).await;
    }

    async fn raw_round_trip(addr: std::net::SocketAddr, req: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(std::time::Duration::from_millis(800), async {
            let mut tmp = [0u8; 8192];
            loop {
                match s.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break,
                }
            }
        })
        .await;
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// `POST /mcp` with the master token and the Accept pair rmcp requires.
    fn post_mcp(body: &str) -> String {
        post_mcp_to("127.0.0.1", body)
    }

    /// [`post_mcp_to`] against a chosen path, for the second mount.
    fn post_mcp_path(path: &str, host: &str, body: &str) -> String {
        post_mcp_to(host, body).replacen("POST /mcp ", &format!("POST {path} "), 1)
    }

    /// [`post_mcp`] with an explicit `Host` header.
    fn post_mcp_to(host: &str, body: &str) -> String {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nAccept: application/json, \
             text/event-stream\r\nContent-Type: application/json\r\n\
             Authorization: Bearer s3cret\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// The control API is stateless streamable HTTP: no `Mcp-Session-Id` is
    /// issued or required, every POST stands alone, `GET /mcp` is not served,
    /// and the server advertises MCP 2025-11-25.
    #[tokio::test]
    async fn mcp_is_stateless_and_advertises_latest_protocol() {
        let addr = serve_real_tools().await;

        // initialize without any session header → 200, latest protocol, and
        // no Mcp-Session-Id handed back.
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
        let r = raw_round_trip(addr, &post_mcp(init)).await;
        assert!(r.contains("200 OK"), "initialize:\n{r}");
        assert!(
            r.contains(r#""protocolVersion":"2025-11-25""#),
            "must advertise 2025-11-25:\n{r}"
        );
        assert!(
            !r.to_ascii_lowercase().contains("mcp-session-id"),
            "stateless: no session id must be issued:\n{r}"
        );

        // A second, unrelated POST (no session header) is served on its own.
        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let r = raw_round_trip(addr, &post_mcp(list)).await;
        assert!(r.contains("200 OK"), "tools/list:\n{r}");
        assert!(
            r.contains(r#""name":"list_sessions""#),
            "tools listed:\n{r}"
        );

        // GET /mcp (the stateful SSE channel) is not part of the contract.
        let get = "GET /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\n\
                   Authorization: Bearer s3cret\r\nConnection: close\r\n\r\n";
        let r = raw_round_trip(addr, get).await;
        assert!(r.contains("405"), "GET must be 405 in stateless mode:\n{r}");
    }

    /// `/mcp/json` is the same tool surface with the framing taken off, so a
    /// reverse proxy may compress it. Both mounts sit behind the same
    /// `authorize` layer; neither changes what the other answers.
    ///
    /// The point of the unframed body is what a proxy can then do with it:
    /// `text/event-stream` is excluded from compression by Caddy's `encode`
    /// matcher and by Cloudflare, so on the live hub `--compressed` returns
    /// byte-identical responses today. `application/json` is not.
    #[tokio::test]
    async fn mcp_json_answers_unframed_and_is_still_behind_the_token() {
        let addr = serve_real_tools().await;
        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;

        let framed = raw_round_trip(addr, &post_mcp(list)).await;
        assert!(
            framed.to_ascii_lowercase().contains("text/event-stream"),
            "/mcp keeps its framing — the long polls' keep-alive rides it:\n{framed}"
        );
        assert!(
            framed.contains("data: {"),
            "/mcp puts the body on a data: line:\n{framed}"
        );

        let plain = raw_round_trip(addr, &post_mcp_path("/mcp/json", "127.0.0.1", list)).await;
        assert!(plain.contains("200 OK"), "/mcp/json:\n{plain}");
        assert!(
            plain
                .to_ascii_lowercase()
                .contains("content-type: application/json"),
            "/mcp/json answers application/json:\n{plain}"
        );
        assert!(
            !plain.contains("data: "),
            "/mcp/json is unframed — no data: line:\n{plain}"
        );
        assert!(
            plain.contains(r#""name":"list_sessions""#),
            "the same tools are behind it:\n{plain}"
        );

        // The second mount is inside the authorize layer, not beside it.
        let no_token = format!(
            "POST /mcp/json HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: application/json, \
             text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{list}",
            list.len()
        );
        let r = raw_round_trip(addr, &no_token).await;
        assert!(
            r.contains("401"),
            "an unauthenticated tool endpoint is the way to get this wrong:\n{r}"
        );
    }

    /// `listChanged` is advertised where it can be delivered: the SSE mount,
    /// whose response stream can carry a notification ahead of the result.
    /// `/mcp/json` answers with the first message the handler sends, so it
    /// neither advertises nor sends one.
    #[tokio::test]
    async fn list_changed_is_advertised_on_the_sse_mount_only() {
        let addr = serve_real_tools().await;
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
        let sse = raw_round_trip(addr, &post_mcp(init)).await;
        assert!(sse.contains(r#""listChanged":true"#), "/mcp:\n{sse}");
        let json = raw_round_trip(addr, &post_mcp_path("/mcp/json", "127.0.0.1", init)).await;
        assert!(json.contains("200 OK"), "/mcp/json:\n{json}");
        assert!(!json.contains("listChanged"), "/mcp/json:\n{json}");
    }

    const LIST_CHANGED: &str = "notifications/tools/list_changed";
    const A_CALL: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"set_friendly_name","arguments":{"session_id":999999,"friendly_name":"x"}}}"#;

    /// A client left connected across a restart holds a list the new process
    /// never served it. Its first call carries the notification ahead of the
    /// result, and the result is still the last frame, which is what every
    /// in-repo reader (`wire::last_event_payload`) takes.
    ///
    /// It keeps being told until it actually lists. One label covers many
    /// long-lived sessions (`master`, `host:<alias>`), so stopping at the
    /// first call let whichever session called first absorb the only notice
    /// its siblings would ever get.
    #[tokio::test]
    async fn a_caller_that_never_listed_is_told_ahead_of_the_result_until_it_lists() {
        let addr = serve_real_tools().await;
        let first = raw_round_trip(addr, &post_mcp(A_CALL)).await;
        let notice = first
            .find(LIST_CHANGED)
            .unwrap_or_else(|| panic!("notified:\n{first}"));
        let result = first
            .find(r#""id":3"#)
            .unwrap_or_else(|| panic!("answered:\n{first}"));
        assert!(
            notice < result,
            "the notification precedes the result:\n{first}"
        );
        let body = &first[first.find("\r\n\r\n").unwrap()..];
        assert!(
            wire::last_event_payload(body).contains("E_NOTFOUND"),
            "the result is the last frame:\n{first}"
        );

        // Still holding the stale list: a second call is told again. Being
        // told is not proof the caller listened.
        let second = raw_round_trip(addr, &post_mcp(A_CALL)).await;
        assert!(second.contains(r#""id":3"#), "answered:\n{second}");
        assert!(
            second.contains(LIST_CHANGED),
            "told again until it lists:\n{second}"
        );

        // Listing is the only thing that stops it.
        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        raw_round_trip(addr, &post_mcp(list)).await;
        let third = raw_round_trip(addr, &post_mcp(A_CALL)).await;
        assert!(third.contains(r#""id":3"#), "answered:\n{third}");
        assert!(
            !third.contains(LIST_CHANGED),
            "listed, so current:\n{third}"
        );
    }

    /// A paired client is told like any other caller: an assistant may hold
    /// one, and every reader that does not care skips the frame (fleet-mobile
    /// takes the first frame with a `result` or `error`). A peer hub, which
    /// may call one tool, is not.
    #[tokio::test]
    async fn a_paired_client_is_told_and_a_peer_is_not() {
        let (addr, store) = serve_real_tools_on(vec![]).await;
        {
            let s = store.lock().unwrap();
            s.insert_client_token("phone", &auth::sha256_hex("client-tok"), "full")
                .unwrap();
            s.insert_client_token("hub-b", &auth::sha256_hex("peer-tok"), "peer")
                .unwrap();
        }
        let as_token =
            |tok: &str| post_mcp(A_CALL).replace("Bearer s3cret", &format!("Bearer {tok}"));

        let client = raw_round_trip(addr, &as_token("client-tok")).await;
        assert!(client.contains(r#""id":3"#), "answered:\n{client}");
        assert!(
            client.contains(LIST_CHANGED),
            "a paired client is told:\n{client}"
        );

        let peer = raw_round_trip(addr, &as_token("peer-tok")).await;
        assert!(peer.contains(r#""id":3"#), "answered:\n{peer}");
        assert!(!peer.contains(LIST_CHANGED), "a peer is not:\n{peer}");
    }

    /// A client that listed on this process holds the current list: nothing
    /// is sent. Neither is anything on `/mcp/json`, where it would replace
    /// the result.
    #[tokio::test]
    async fn a_caller_that_listed_or_uses_the_json_mount_is_not_told() {
        let addr = serve_real_tools().await;
        let json = raw_round_trip(addr, &post_mcp_path("/mcp/json", "127.0.0.1", A_CALL)).await;
        assert!(json.contains(r#""id":3"#), "/mcp/json answered:\n{json}");
        assert!(!json.contains(LIST_CHANGED), "/mcp/json:\n{json}");

        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        raw_round_trip(addr, &post_mcp(list)).await;
        let r = raw_round_trip(addr, &post_mcp(A_CALL)).await;
        assert!(r.contains(r#""id":3"#), "answered:\n{r}");
        assert!(!r.contains(LIST_CHANGED), "listed, so current:\n{r}");
    }

    /// `/metrics` answers the master token and refuses everything else with a
    /// sentence. A per-host token and a paired phone are both callers it
    /// reports ON; letting either read the figures would make a read-only
    /// device a traffic monitor for the operator's own work.
    #[tokio::test]
    async fn metrics_answers_the_master_token_and_refuses_the_rest() {
        let addr = serve_real_tools().await;

        // A call to count.
        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        raw_round_trip(addr, &post_mcp(list)).await;

        let get = |auth: &str| {
            format!(
                "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Authorization: Bearer {auth}\r\nConnection: close\r\n\r\n"
            )
        };
        let r = raw_round_trip(addr, &get("s3cret")).await;
        assert!(r.contains("200 OK"), "master:\n{r}");
        assert!(
            r.contains("fleet_tool_calls_total"),
            "the exposition must carry the call counter:\n{r}"
        );
        assert!(
            r.to_ascii_lowercase().contains("text/plain"),
            "Prometheus scrapes text/plain:\n{r}"
        );
        // No token at all is the authorize layer's answer, not the handler's.
        let r = raw_round_trip(
            addr,
            "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(r.contains("401"), "unauthenticated:\n{r}");
    }

    /// rmcp keeps its own DNS-rebinding Host check (loopback only by
    /// default); the fleet allowlist must reach it, or a public Host that
    /// passed fleet's `authorize` layer is still refused with 403 by rmcp.
    #[tokio::test]
    async fn real_service_accepts_an_allowlisted_public_host() {
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

        let addr = serve_real_tools_with(vec!["fleet.example.com".to_string()]).await;
        let r = raw_round_trip(addr, &post_mcp_to("fleet.example.com", init)).await;
        assert!(r.contains("200 OK"), "allowlisted public Host:\n{r}");
        assert!(
            r.contains(r#""protocolVersion""#),
            "initialize result:\n{r}"
        );
        let r = raw_round_trip(addr, &post_mcp_to("other.example.com", init)).await;
        assert!(r.contains("403"), "unlisted Host:\n{r}");
        let r = raw_round_trip(addr, &post_mcp(init)).await;
        assert!(
            r.contains("200 OK"),
            "loopback alongside an allowlist:\n{r}"
        );

        // An empty fleet allowlist still serves loopback (and only loopback).
        let addr = serve_real_tools().await;
        let r = raw_round_trip(addr, &post_mcp(init)).await;
        assert!(r.contains("200 OK"), "loopback, empty allowlist:\n{r}");
        let r = raw_round_trip(addr, &post_mcp_to("localhost:1234", init)).await;
        assert!(r.contains("200 OK"), "localhost, empty allowlist:\n{r}");
        let r = raw_round_trip(addr, &post_mcp_to("fleet.example.com", init)).await;
        assert!(r.contains("403"), "public Host, empty allowlist:\n{r}");
    }

    /// The desktop embeds the same server but opens its store with the
    /// frontend's own bus, so there is nothing to stream: `/events` must say
    /// so in as many words rather than 404 (which reads as "wrong URL") or
    /// hang on an empty stream.
    #[tokio::test]
    async fn events_is_unavailable_without_a_bus() {
        let addr = serve_real_tools().await;
        let r = raw_round_trip(addr, &get_events(Some("s3cret"), "")).await;
        assert!(r.contains("503"), "expected 503 without a bus:\n{r}");
        assert!(
            r.contains(events_route::NOT_ENABLED),
            "expected the documented reason:\n{r}"
        );
    }

    /// `GET /events` with the master token and an optional raw query string.
    fn get_events(auth: Option<&str>, query: &str) -> String {
        get_events_resuming(auth, query, None)
    }

    /// [`get_events`] with a `Last-Event-ID`, the header a reconnecting
    /// client sends to say where it got to.
    fn get_events_resuming(auth: Option<&str>, query: &str, last_id: Option<&str>) -> String {
        let mut h = format!(
            "GET /events{query} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Accept: text/event-stream\r\n"
        );
        if let Some(a) = auth {
            h.push_str(&format!("Authorization: Bearer {a}\r\n"));
        }
        if let Some(id) = last_id {
            h.push_str(&format!("Last-Event-ID: {id}\r\n"));
        }
        h.push_str("\r\n");
        h
    }

    /// The same app shape as [`serve_real_tools`], with an event source
    /// wired to `bus` — what `fleet-hub serve` builds.
    async fn serve_with_events(
        bus: &Arc<crate::events::BroadcastEventBus>,
    ) -> std::net::SocketAddr {
        serve_with_events_every(bus, events_route::KEEPALIVE_INTERVAL).await
    }

    /// [`serve_with_events`] with a shortened heartbeat.
    async fn serve_with_events_every(
        bus: &Arc<crate::events::BroadcastEventBus>,
        keepalive: std::time::Duration,
    ) -> std::net::SocketAddr {
        serve_events_app(
            bus,
            keepalive,
            CancellationToken::new(),
            Arc::new(Mutex::new(Store::open_in_memory().unwrap())),
        )
        .await
        .0
    }

    /// [`serve_with_events`], also taking the server's shutdown token and the
    /// store the route re-reads, and handing back the route state so a test
    /// can watch a stream slot free up.
    async fn serve_events_app(
        bus: &Arc<crate::events::BroadcastEventBus>,
        keepalive: std::time::Duration,
        stop: CancellationToken,
        store: Arc<Mutex<Store>>,
    ) -> (std::net::SocketAddr, EventsState) {
        use axum::routing::any;
        use std::net::Ipv4Addr;
        let hook_state = hooks::HookState {
            store: Arc::clone(&store),
            ssh: Arc::new(SshClient::new()),
        };
        let auth_state = AuthState {
            master: Arc::new("s3cret".to_string()),
            store: Arc::clone(&store),
            allowed_hosts: Arc::new(vec![]),
            tokens: None,
            rate: Arc::new(RateLimiter::new()),
        };
        let pair_state = pairing::PairState::new(
            Arc::clone(&store),
            Arc::new(pairing::PendingPairings::new()),
            Arc::new(RateLimiter::new()),
            "https://fleet.example.com".to_string(),
        );
        // The feed, not a bare subscriber: `/events` resumes from the bus's
        // own replay history, and a harness without it could not exercise it.
        let events_state = EventsState::new(Some(Arc::clone(bus).into()), Arc::clone(&store))
            .with_keepalive(keepalive)
            .with_shutdown(stop);
        let app = build_app(
            metrics::MetricsState {
                metrics: Arc::new(metrics::Metrics::new()),
                streams: guard::LongPollLimiter::new(guard::MAX_LONG_POLLS_PER_CALLER),
                store: Arc::clone(&store),
                read_pool: None,
                stats: crate::service::tick::tick_stats(),
            },
            any(|| async { "MCP_OK" }),
            None,
            hook_state,
            auth_state,
            pair_state,
            events_state.clone(),
            crate::agent::ws::AgentWsState::disabled(),
            report_route::ReportState::new(Arc::clone(&store)),
        );
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        (addr, events_state)
    }

    /// One open SSE connection, read incrementally: unlike `raw_round_trip`
    /// the server never closes a stream, so the test reads until it has seen
    /// what it is waiting for and then drops the socket.
    struct SseConn {
        sock: tokio::net::TcpStream,
        seen: String,
    }

    impl SseConn {
        async fn open(addr: std::net::SocketAddr, auth: Option<&str>, query: &str) -> Self {
            Self::open_resuming(addr, auth, query, None).await
        }

        /// [`SseConn::open`] with a `Last-Event-ID`.
        async fn open_resuming(
            addr: std::net::SocketAddr,
            auth: Option<&str>,
            query: &str,
            last_id: Option<&str>,
        ) -> Self {
            use tokio::io::AsyncWriteExt;
            let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
            sock.write_all(get_events_resuming(auth, query, last_id).as_bytes())
                .await
                .unwrap();
            Self {
                sock,
                seen: String::new(),
            }
        }

        /// Read until `needle` shows up, or fail after 2 s — a hang must fail
        /// the test, not block the suite.
        async fn wait_for(&mut self, needle: &str) -> &str {
            use tokio::io::AsyncReadExt;
            let deadline = std::time::Duration::from_secs(2);
            let read = tokio::time::timeout(deadline, async {
                let mut tmp = [0u8; 4096];
                while !self.seen.contains(needle) {
                    match self.sock.read(&mut tmp).await {
                        Ok(0) => break,
                        Ok(n) => self.seen.push_str(&String::from_utf8_lossy(&tmp[..n])),
                        Err(_) => break,
                    }
                }
            })
            .await;
            assert!(
                read.is_ok() && self.seen.contains(needle),
                "waited for {needle:?}; stream so far:\n{}",
                self.seen
            );
            &self.seen
        }

        /// Everything this stream said over `ms` milliseconds. The negative
        /// assertion [`SseConn::wait_for`] cannot make: "this frame did NOT
        /// arrive" has no needle to wait for, so the only honest shape is to
        /// listen for a bounded while and look at what came.
        async fn read_for(&mut self, ms: u64) -> &str {
            use tokio::io::AsyncReadExt;
            let _ = tokio::time::timeout(std::time::Duration::from_millis(ms), async {
                let mut tmp = [0u8; 4096];
                loop {
                    match self.sock.read(&mut tmp).await {
                        Ok(0) => break,
                        Ok(n) => self.seen.push_str(&String::from_utf8_lossy(&tmp[..n])),
                        Err(_) => break,
                    }
                }
            })
            .await;
            &self.seen
        }
    }

    /// **THE REPLAY RULE at the route** (multi-user M1, T9d): a reconnect
    /// carrying a `Last-Event-ID` is answered `resumed: false` and replayed
    /// nothing. [`Caller::view_scope`](auth::Caller::view_scope) never
    /// builds [`ViewScope::internal`], so that is every caller there is —
    /// the master included, as here.
    ///
    /// **This is a deliberate product cost, named rather than hidden.** The
    /// resume existed because a phone paid 61 335 B and three round trips
    /// every time it went through a lift, a tunnel or an app switch; it now
    /// pays that again on every reconnect. The two mechanisms that tried to
    /// make the ring safe to replay were both unsound (see
    /// `events_route::Delivery`): judging a frame by the facts it carries
    /// describes the fleet as it WAS, and judging it against the row holding
    /// its id now needs a birth marker, which `sessions.created_at` is not —
    /// it is the remote host's tmux clock. Giving a row a hub-minted
    /// `born_seq` would let the resume come back; that is an owner decision,
    /// not something to re-derive here.
    ///
    /// What the test still pins: a row frame carries the `id:` a resume
    /// would name, the `ready` frame says `resumed: false` plainly (which is
    /// what the desktop bridge re-lists on), and the reconnected stream is
    /// LIVE — it just starts from now.
    #[tokio::test]
    async fn a_reconnect_is_told_to_re_list_instead_of_being_replayed_to() {
        use crate::events::{BroadcastEventBus, EventBus, RowChange};
        let bus = Arc::new(BroadcastEventBus::default());
        let addr = serve_with_events(&bus).await;

        let mut first = SseConn::open(addr, Some("s3cret"), "").await;
        first.wait_for("event: ready").await;
        bus.emit(&RowChange::WorktreeRemoved(1));
        let seen = first.wait_for("event: worktree:removed").await.to_string();
        // Every row frame still carries an id: the wire did not change.
        let id = seen
            .lines()
            .find_map(|l| l.strip_prefix("id: "))
            .expect("a row frame must carry an id")
            .trim()
            .to_string();
        drop(first);

        // Two changes while nothing is connected. The ring records them —
        // and will not hand them to this caller.
        bus.emit(&RowChange::WorktreeRemoved(2));
        bus.emit(&RowChange::WorktreeRemoved(3));

        let mut again = SseConn::open_resuming(addr, Some("s3cret"), "", Some(&id)).await;
        let head = again.wait_for("event: ready").await.to_string();
        assert!(
            head.contains("\"resumed\":false"),
            "the ready frame must tell the client to re-list:\n{head}"
        );
        let quiet = again.read_for(300).await.to_string();
        for missed in [r#"data: {"id":2}"#, r#"data: {"id":3}"#] {
            assert!(
                !quiet.contains(missed),
                "nothing out of the ring reaches a caller:\n{quiet}"
            );
        }
        // And the stream is live from now on.
        bus.emit(&RowChange::WorktreeRemoved(4));
        again.wait_for(r#"data: {"id":4}"#).await;
    }

    /// A phone away longer than the ring's grace window must be told to
    /// re-list. The bus stops recording then, and the change it did not record
    /// used to leave no trace: the ring still reached back to the phone's id,
    /// `ready` said `resumed: true`, and the killed session stayed on screen.
    #[tokio::test]
    async fn a_resume_across_an_unrecorded_gap_is_refused() {
        use crate::events::{BroadcastEventBus, EventBus, RowChange};
        let bus = Arc::new(BroadcastEventBus::default());
        let addr = serve_with_events(&bus).await;

        let mut first = SseConn::open(addr, Some("s3cret"), "").await;
        first.wait_for("event: ready").await;
        // `worktree:removed`, for the reason the test above states.
        bus.emit(&RowChange::WorktreeRemoved(1));
        let seen = first.wait_for("event: worktree:removed").await.to_string();
        let id = seen
            .lines()
            .find_map(|l| l.strip_prefix("id: "))
            .expect("a row frame must carry an id")
            .trim()
            .to_string();
        drop(first);
        // Wait for the server to notice the disconnect, so nothing is
        // subscribed when the grace window runs out.
        for _ in 0..100 {
            if bus.receiver_count() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(bus.receiver_count(), 0);
        bus.expire_grace_for_test();
        bus.emit(&RowChange::WorktreeRemoved(2));

        let mut again = SseConn::open_resuming(addr, Some("s3cret"), "", Some(&id)).await;
        let head = again.wait_for("event: ready").await.to_string();
        assert!(
            head.contains("\"resumed\":false"),
            "a gap the ring never recorded must not be resumed across:\n{head}"
        );
    }

    /// An id this hub never minted — a restarted process, a mangled header —
    /// must not be replayed against the current sequence. Saying so lets the
    /// client re-list; pretending would leave it convinced it was current.
    #[tokio::test]
    async fn an_unknown_last_event_id_is_refused_and_says_so() {
        use crate::events::BroadcastEventBus;
        let bus = Arc::new(BroadcastEventBus::default());
        let addr = serve_with_events(&bus).await;

        let mut sse = SseConn::open_resuming(addr, Some("s3cret"), "", Some("999999-5")).await;
        let head = sse.wait_for("event: ready").await.to_string();
        assert!(
            head.contains("\"resumed\":false"),
            "a foreign generation must not be replayed:\n{head}"
        );
    }

    /// `?fields=` keeps a phone from decoding columns it never draws. The
    /// measured session row is ~1 227 B of which about a third is fields no
    /// screen reads.
    #[tokio::test]
    async fn fields_projects_the_payload_and_the_ready_frame_echoes_it() {
        use crate::events::{BroadcastEventBus, EventBus};
        let bus = Arc::new(BroadcastEventBus::default());
        let addr = serve_with_events(&bus).await;

        let mut sse = SseConn::open(addr, Some("s3cret"), "?fields=alias").await;
        let head = sse.wait_for("event: ready").await.to_string();
        assert!(
            head.contains(r#""fields":["alias"]"#),
            "the ready frame echoes what was honoured:\n{head}"
        );

        bus.host_removed("box");
        let frame = sse.wait_for("event: host:removed").await.to_string();
        assert!(
            frame.contains(r#"data: {"alias":"box"}"#),
            "the asked-for key survives:\n{frame}"
        );

        // And a key that was not asked for does not.
        let mut narrow = SseConn::open(addr, Some("s3cret"), "?fields=nothing_like_this").await;
        narrow.wait_for("event: ready").await;
        bus.host_removed("box2");
        let frame = narrow.wait_for("event: host:removed").await.to_string();
        assert!(
            frame.contains("data: {}"),
            "an unasked-for key is projected away:\n{frame}"
        );
    }

    /// The ready frame names this fleet once it has an id, and says `null`
    /// before — never minting one itself, since opening a stream must not
    /// write (multi-hub design D8: a desktop spots one hub added twice).
    #[tokio::test]
    async fn the_ready_frame_carries_the_fleet_id_without_minting_one() {
        use crate::events::BroadcastEventBus;
        let bus = Arc::new(BroadcastEventBus::default());
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let (addr, _) = serve_events_app(
            &bus,
            events_route::KEEPALIVE_INTERVAL,
            CancellationToken::new(),
            Arc::clone(&store),
        )
        .await;

        let mut before = SseConn::open(addr, Some("s3cret"), "").await;
        let head = before.wait_for("event: ready").await.to_string();
        assert!(
            head.contains("\"fleet_id\":null"),
            "no id yet reads null:\n{head}"
        );
        assert_eq!(
            crate::service::address::stored_local_fleet_id(&store).unwrap(),
            None,
            "opening a stream must not mint the fleet id"
        );

        let id = crate::service::address::ensure_local_fleet_id(&store).unwrap();
        let mut after = SseConn::open(addr, Some("s3cret"), "").await;
        let head = after.wait_for("event: ready").await.to_string();
        assert!(
            head.contains(&format!("\"fleet_id\":\"{id}\"")),
            "a minted id is reported:\n{head}"
        );
    }

    /// The stream itself: authenticated, `text/event-stream`, a `ready` frame
    /// first, then one frame per change emitted AFTER the subscription — the
    /// whole reason a phone can stop polling.
    #[tokio::test]
    async fn events_streams_changes_emitted_after_subscribing() {
        use crate::events::{BroadcastEventBus, EventBus, RowChange};
        let bus = Arc::new(BroadcastEventBus::default());
        let addr = serve_with_events(&bus).await;

        let mut sse = SseConn::open(addr, Some("s3cret"), "").await;
        let head = sse.wait_for("event: ready").await.to_string();
        assert!(head.contains("200 OK"), "expected 200:\n{head}");
        assert!(
            head.to_ascii_lowercase().contains("text/event-stream"),
            "expected an SSE content type:\n{head}"
        );
        // The ready frame carries the server version and its clock, so a
        // reconnecting client can tell a restart from a hiccup.
        assert!(
            head.contains(crate::app_version::get()) && head.contains("\"now\""),
            "the ready frame must carry version and now:\n{head}"
        );
        // The wire-contract revision: additive next to `version`/`now`, and
        // this is a client's only way to tell "an older hub whose rows I
        // still understand" from "a hub whose rows changed shape under me".
        assert!(
            head.contains(&format!(
                "\"contract\":{}",
                crate::wire_contract::CONTRACT_REVISION
            )),
            "the ready frame must carry the wire-contract revision:\n{head}"
        );

        // Emitted only now, with the subscription already live.
        // `worktree:removed` rather than a synthetic `session:killed`: a
        // session frame is person-fenced since multi-user M1 (see
        // `a_reconnect_resumes_from_its_last_event_id`'s note).
        bus.emit(&RowChange::WorktreeRemoved(42));
        let frame = sse.wait_for("event: worktree:removed").await.to_string();
        assert!(
            frame.contains(r#"data: {"id":42}"#),
            "the payload must be the frontend's:\n{frame}"
        );

        // `?kinds=host` drops another kind's change and passes a host one.
        let mut filtered = SseConn::open(addr, Some("s3cret"), "?kinds=host").await;
        filtered.wait_for("event: ready").await;
        bus.emit(&RowChange::WorktreeRemoved(43));
        bus.host_removed("box");
        let seen = filtered.wait_for("event: host:removed").await.to_string();
        assert!(
            !seen.contains("worktree:removed"),
            "?kinds=host must drop other kinds:\n{seen}"
        );
        assert!(
            seen.contains(r#"data: {"alias":"box"}"#),
            "the host payload:\n{seen}"
        );

        // A stream is not a public resource: no token, no stream.
        let unauth = raw_round_trip(addr, &get_events(None, "")).await;
        assert!(
            unauth.contains("401"),
            "expected 401 without a token:\n{unauth}"
        );
        // Nor does a token in the URL open one (it would land in proxy logs).
        auth_bucket_refilled().await;
        let via_query = raw_round_trip(addr, &get_events(None, "?token=s3cret")).await;
        assert!(
            via_query.contains("401"),
            "a query token must not open a stream:\n{via_query}"
        );
    }

    // ---- the live stream's person fence (multi-user M1, T9) --------------

    /// Two people, one private session, one device each — the M1 scenario,
    /// end to end over a real socket.
    ///
    /// A unit test on `fence_frame` alone would not have caught the hole T9
    /// closed: `rescope` was `caller.is_scoped().then(…)`, which is FALSE
    /// for an unbound paired client (a person's device), so both of its
    /// consumers sat behind an `if let Some(…)` that never fired for exactly
    /// the caller M1 fences. Only a stream can say whether a frame arrived.
    struct TwoPeople {
        addr: std::net::SocketAddr,
        store: Arc<Mutex<Store>>,
        bus: Arc<crate::events::BroadcastEventBus>,
        session: i64,
        ada: i64,
        bob: i64,
    }

    impl TwoPeople {
        /// `keepalive` is short so a stream that must END can be seen to end
        /// without waiting out the production fifteen seconds.
        async fn new(keepalive: std::time::Duration) -> Self {
            let bus = Arc::new(crate::events::BroadcastEventBus::default());
            let store = Store::open_with_bus_in_memory(
                Arc::clone(&bus) as Arc<dyn crate::events::EventBus>
            )
            .unwrap();
            store.upsert_host("h").unwrap();
            let ada = store.create_person("ada", None).unwrap().id;
            let bob = store.create_person("bob", None).unwrap().id;
            let cleo = store.create_person("cleo", None).unwrap().id;
            let session = store
                .upsert_session("s-ada", "h", None, None, 1, 1, "running", None)
                .unwrap();
            assert!(store.claim_if_unclaimed(session, Some(ada)).unwrap());
            for (name, token, person) in [
                ("phone-ada", "tok-ada", ada),
                ("phone-bob", "tok-bob", bob),
                ("phone-cleo", "tok-cleo", cleo),
            ] {
                store
                    .insert_client_token(name, &auth::sha256_hex(token), "full")
                    .unwrap();
                store.set_client_person(name, Some(person)).unwrap();
            }
            let store = Arc::new(Mutex::new(store));
            let addr = serve_events_app(
                &bus,
                keepalive,
                CancellationToken::new(),
                Arc::clone(&store),
            )
            .await
            .0;
            TwoPeople {
                addr,
                store,
                bus,
                session,
                ada,
                bob,
            }
        }

        async fn stream(&self, token: &str) -> SseConn {
            let mut c = SseConn::open(self.addr, Some(token), "").await;
            c.wait_for("event: ready").await;
            c
        }

        fn row(&self) -> crate::store::SessionRow {
            let s = self.store.lock().unwrap();
            s.get_session_by_id(self.session).unwrap().unwrap()
        }
    }

    /// The finding, as an assertion: one `GET /events` from a second
    /// person's own device used to receive every `session:created` /
    /// `session:updated` frame in the fleet, each carrying a whole
    /// `SessionRow`.
    #[tokio::test]
    async fn a_stream_carries_the_owners_session_and_not_a_strangers() {
        use crate::events::EventBus;
        let fx = TwoPeople::new(events_route::KEEPALIVE_INTERVAL).await;
        let mut owner = fx.stream("tok-ada").await;
        let mut stranger = fx.stream("tok-cleo").await;

        fx.bus.session_updated(&fx.row());
        let seen = owner.wait_for("event: session:updated").await.to_string();
        assert!(
            seen.contains("s-ada"),
            "the owner receives their own row, whole:\n{seen}"
        );
        let quiet = stranger.read_for(300).await.to_string();
        assert!(
            !quiet.contains("session:updated") && !quiet.contains("s-ada"),
            "a second person's device must receive nothing about it:\n{quiet}"
        );
    }

    /// `session:killed` has no row left to look up, so it carries the facts
    /// — and reaches the owner only.
    #[tokio::test]
    async fn a_kill_frame_reaches_the_owner_and_not_a_stranger() {
        let fx = TwoPeople::new(events_route::KEEPALIVE_INTERVAL).await;
        let mut owner = fx.stream("tok-ada").await;
        let mut stranger = fx.stream("tok-cleo").await;
        {
            let s = fx.store.lock().unwrap();
            s.delete_session(fx.session).unwrap();
        }
        let seen = owner.wait_for("event: session:killed").await.to_string();
        assert!(
            seen.contains(&format!("\"id\":{}", fx.session)),
            "the owner is told their session is gone:\n{seen}"
        );
        let quiet = stranger.read_for(300).await.to_string();
        assert!(
            !quiet.contains("session:killed"),
            "and a stranger is not told that it ever existed:\n{quiet}"
        );
    }

    /// Sharing announces itself (a grant mutates no `sessions` column, so
    /// before T9 it emitted nothing at all), and the announcement goes to
    /// the two people a share is between.
    ///
    /// **The recipient's EXISTING stream ends rather than widening in
    /// place**, and that is the design, not a shortfall: the stream is
    /// fenced by the scope it opened under, a scope that moved ENDS it
    /// (`read_scope` beside `client_is_live`), and the client reconnects and
    /// re-lists — which repairs its whole picture rather than the one row a
    /// frame would have carried. The owner's scope did not move, so the
    /// owner's stream carries both frames; a third person's scope did not
    /// move either, and carries neither.
    #[tokio::test]
    async fn sharing_announces_itself_to_the_owner_and_to_nobody_uninvolved() {
        let fx = TwoPeople::new(std::time::Duration::from_millis(50)).await;
        let mut owner = fx.stream("tok-ada").await;
        let mut recipient = fx.stream("tok-bob").await;
        let mut stranger = fx.stream("tok-cleo").await;

        {
            let s = fx.store.lock().unwrap();
            s.grant_session(
                fx.session,
                crate::store::GrantRecipient::Person(fx.bob),
                crate::store::GRANT_WATCH,
                fx.ada,
            )
            .unwrap();
        }
        let seen = owner.wait_for("event: grant:changed").await.to_string();
        assert!(
            seen.contains("event: session:updated"),
            "the row itself goes out too — a bumped `row_version`, the \
             `announce_org_moves` shape:\n{seen}"
        );
        assert!(
            seen.contains(&format!("\"person_id\":{}", fx.bob)) && seen.contains("\"watch\""),
            "the grant frame names the person and the level:\n{seen}"
        );

        // The recipient's stream was opened under a scope that no longer
        // describes them: it ends, and the reconnect re-lists.
        let ended = recipient.read_for(400).await.to_string();
        assert!(
            ended.contains("\r\n0\r\n\r\n"),
            "a stream whose caller's scope moved must end:\n{ended}"
        );

        let quiet = stranger.read_for(300).await.to_string();
        assert!(
            !quiet.contains("grant:changed") && !quiet.contains("session:updated"),
            "a third person hears nothing about somebody else's share:\n{quiet}"
        );
        assert!(
            !quiet.contains("\r\n0\r\n\r\n"),
            "…and their own stream is not disturbed by it:\n{quiet}"
        );
    }

    /// Once shared, the recipient's NEW stream carries the row — and a
    /// revoke drops that stream within one beat (the ≤15 s bound in
    /// `docs/hub.md`, which this test asks for in 50 ms).
    #[tokio::test]
    async fn a_grantees_stream_carries_the_shared_row_until_it_is_revoked() {
        use crate::events::EventBus;
        let fx = TwoPeople::new(std::time::Duration::from_millis(50)).await;
        {
            let s = fx.store.lock().unwrap();
            s.grant_session(
                fx.session,
                crate::store::GrantRecipient::Person(fx.bob),
                crate::store::GRANT_WATCH,
                fx.ada,
            )
            .unwrap();
        }
        let mut recipient = fx.stream("tok-bob").await;
        fx.bus.session_updated(&fx.row());
        let seen = recipient
            .wait_for("event: session:updated")
            .await
            .to_string();
        assert!(seen.contains("s-ada"), "the shared row arrives:\n{seen}");

        {
            let s = fx.store.lock().unwrap();
            s.revoke_session_grant(fx.session, fx.bob, fx.ada).unwrap();
        }
        let ended = recipient.read_for(400).await.to_string();
        assert!(
            ended.contains("\r\n0\r\n\r\n"),
            "a revoked share must drop the stream within one beat:\n{ended}"
        );
        // Nothing after the revoke reaches it.
        fx.bus.session_updated(&fx.row());
        let after = recipient.read_for(200).await.to_string();
        let last_frame = after.rfind("event: session:updated").unwrap();
        assert!(
            last_frame < after.rfind("\r\n0\r\n\r\n").unwrap(),
            "no frame after the stream ended:\n{after}"
        );
    }

    /// A `task:updated` frame carries the whole `TaskRow` — `prompt`,
    /// `result`, `error`: the paragraphs the two Claudes wrote. Before T9
    /// `fence_frame` returned early for every kind that was not `session`,
    /// so every task in the fleet was broadcast to every open stream.
    #[tokio::test]
    async fn a_task_frame_is_fenced_by_the_sessions_it_names() {
        use crate::events::EventBus;
        let fx = TwoPeople::new(events_route::KEEPALIVE_INTERVAL).await;
        let mut owner = fx.stream("tok-ada").await;
        let mut stranger = fx.stream("tok-cleo").await;
        // A REAL row: `fence_task_frame` re-reads the task by its id rather
        // than trusting the payload (T9d), because the fence's own input
        // (`detached_at`) is `#[serde(skip)]` and never on a frame.
        let task = {
            let s = fx.store.lock().unwrap();
            let t = s
                .insert_task(
                    Some(fx.session),
                    Some(fx.session),
                    "CONFIDENTIAL-PROMPT",
                    "abcd1234",
                )
                .unwrap();
            s.finish_task(t.id, "done", Some("CONFIDENTIAL-RESULT"), None)
                .unwrap()
                .0
                .expect("the task is there")
        };
        fx.bus.task_updated(&task);
        let seen = owner.wait_for("event: task:updated").await.to_string();
        assert!(seen.contains("CONFIDENTIAL-RESULT"), "{seen}");
        let quiet = stranger.read_for(300).await.to_string();
        assert!(
            !quiet.contains("CONFIDENTIAL"),
            "another person's task must not be broadcast:\n{quiet}"
        );
    }

    /// `move:progress` names the source session and the host it is moving
    /// to. Also never reached before T9.
    #[tokio::test]
    async fn a_move_progress_frame_is_fenced_by_its_session() {
        use crate::events::EventBus;
        let fx = TwoPeople::new(events_route::KEEPALIVE_INTERVAL).await;
        let mut owner = fx.stream("tok-ada").await;
        let mut stranger = fx.stream("tok-cleo").await;
        fx.bus.move_progress(&crate::events::MoveProgress {
            session_id: fx.session,
            to_host: "elsewhere".into(),
            step: crate::events::MoveStep::Check,
            index: 1,
            total: 9,
            state: crate::events::MoveStepState::Started,
            detail: None,
        });
        owner.wait_for("event: move:progress").await;
        let quiet = stranger.read_for(300).await.to_string();
        assert!(
            !quiet.contains("move:progress") && !quiet.contains("elsewhere"),
            "another person's move must not be broadcast:\n{quiet}"
        );
    }

    /// The replay rule at the route for a PAIRED device, and for both sides
    /// of a grant (multi-user M1, T9d).
    ///
    /// This test used to prove the narrower thing: that a `Last-Event-ID`
    /// minted under one scope is refused after the scope moves (a revoked
    /// grant), while an unchanged scope keeps its resume — the
    /// `scope_fingerprint` folded into the id's generation half. The
    /// fingerprint is still there and still per-caller
    /// (`events_route::tests::the_frame_ids_generation_follows_the_callers_scope`), but it is now
    /// belt-and-braces: no caller is replayed to at all, so the answer is
    /// `resumed: false` either way and the grantee is not described by a
    /// frame about the interval it held no grant in — by construction rather
    /// than by a comparison.
    #[tokio::test]
    async fn no_paired_device_is_replayed_to_before_or_after_a_revoke() {
        use crate::events::EventBus;
        let fx = TwoPeople::new(std::time::Duration::from_millis(50)).await;
        {
            let s = fx.store.lock().unwrap();
            s.grant_session(
                fx.session,
                crate::store::GrantRecipient::Person(fx.bob),
                crate::store::GRANT_WATCH,
                fx.ada,
            )
            .unwrap();
        }
        let mut recipient = fx.stream("tok-bob").await;
        fx.bus.session_updated(&fx.row());
        let seen = recipient
            .wait_for("event: session:updated")
            .await
            .to_string();
        let id = seen
            .lines()
            .find_map(|l| l.strip_prefix("id: "))
            .expect("a row frame carries an id")
            .trim()
            .to_string();
        drop(recipient);

        // The same id, resumed by the same device under an UNCHANGED scope.
        let mut same = SseConn::open_resuming(fx.addr, Some("tok-bob"), "", Some(&id)).await;
        let head = same.wait_for("event: ready").await.to_string();
        assert!(
            head.contains("\"resumed\":false"),
            "the ring is nobody's to replay, scope change or not:\n{head}"
        );
        drop(same);

        {
            let s = fx.store.lock().unwrap();
            s.revoke_session_grant(fx.session, fx.bob, fx.ada).unwrap();
        }
        let mut after = SseConn::open_resuming(fx.addr, Some("tok-bob"), "", Some(&id)).await;
        let head = after.wait_for("event: ready").await.to_string();
        assert!(
            head.contains("\"resumed\":false"),
            "a scope that moved must force a re-list:\n{head}"
        );
        // Nothing out of the ring reaches the revoked grantee either — the
        // half this test was originally written to prove.
        let quiet = after.read_for(300).await.to_string();
        assert!(
            !quiet.contains("event: session:updated"),
            "a revoked grantee must not be handed the interval it held a \
             grant in:\n{quiet}"
        );
        // The OWNER, whose scope never moved, is told to re-list too: the
        // rule is the ring, not the scope.
        let mut owner = SseConn::open(fx.addr, Some("tok-ada"), "").await;
        owner.wait_for("event: ready").await;
        fx.bus.session_updated(&fx.row());
        let seen = owner.wait_for("event: session:updated").await.to_string();
        let owner_id = seen
            .lines()
            .find_map(|l| l.strip_prefix("id: "))
            .expect("an id")
            .trim()
            .to_string();
        drop(owner);
        let mut again = SseConn::open_resuming(fx.addr, Some("tok-ada"), "", Some(&owner_id)).await;
        let head = again.wait_for("event: ready").await.to_string();
        assert!(
            head.contains("\"resumed\":false"),
            "and her stream is live from now, not resumed:\n{head}"
        );
        fx.bus.session_updated(&fx.row());
        again.wait_for("event: session:updated").await;
    }

    /// A subscriber that falls behind the ring is told how much it missed and
    /// the stream ends — the bus never waits for it. The emits below run
    /// without an await, so the server task cannot drain between them.
    #[tokio::test]
    async fn a_lagging_stream_is_told_and_closed() {
        use crate::events::{BroadcastEventBus, EventBus};
        let bus = Arc::new(BroadcastEventBus::new(2));
        let addr = serve_with_events(&bus).await;
        let mut sse = SseConn::open(addr, Some("s3cret"), "").await;
        sse.wait_for("event: ready").await;

        for i in 0..50 {
            bus.emit(&crate::events::RowChange::WorktreeRemoved(i));
        }
        let seen = sse.wait_for("event: lagged").await.to_string();
        // The FRAME is the signal ("there is a hole, re-list"). The COUNT is
        // the bus's global lag, so it reaches only the hub's own reader
        // (multi-user M1, T9e): it is the same fleet-rate oracle the frame
        // `id:` used to carry, and a sampleable one — open a stream, do not
        // read it, read the number. The master is not that reader.
        assert!(
            !seen.contains(r#""skipped":"#),
            "a caller that may not see every frame must not be told how many \
             it missed:\n{seen}"
        );
        // …and the stream ENDED rather than streaming on with a hole in it:
        // the chunked body is terminated (the socket itself stays up — HTTP
        // keep-alive — so EOF is not the signal to look for).
        let ended = sse.wait_for("\r\n0\r\n\r\n").await.to_string();
        assert!(
            ended.rfind("event: lagged") < ended.rfind("\r\n0\r\n\r\n"),
            "the lagged frame must be the last one:\n{ended}"
        );
    }

    /// **A stream's `id:` counts the frames THIS caller was served, not the
    /// fleet's** (multi-user M1, T9e).
    ///
    /// `frame_id` used to stamp the bus's global `seq` for everybody, so a
    /// caller that may see one session of fifty watched its ids jump by
    /// exactly the number of frames the fence had dropped — a live activity
    /// counter for every private session on the hub. T9b accepted that
    /// because the global number is the key of the one shared replay ring;
    /// T9d's replay rule removed the reason, since no such caller is
    /// replayed to at all and the seq it sends back is never read.
    ///
    /// Bob may not see Ada's private session, so the two `session:updated`
    /// frames below are fenced out of his stream — and his ids must still
    /// run 1, 2 over the two `worktree:removed` frames he does get.
    #[tokio::test]
    async fn a_fenced_out_frame_leaves_no_gap_in_a_callers_ids() {
        use crate::events::{EventBus, RowChange};
        let fx = TwoPeople::new(events_route::KEEPALIVE_INTERVAL).await;
        let mut bob = fx.stream("tok-bob").await;

        // Four frames, alternating: Ada's private row (fenced out of Bob's
        // stream) and a worktree removal (content-free, so he gets it).
        for i in 1..=2 {
            fx.bus.session_updated(&fx.row());
            fx.bus.emit(&RowChange::WorktreeRemoved(i));
        }
        let seen = bob.wait_for(r#"data: {"id":2}"#).await.to_string();
        assert!(
            !seen.contains("event: session:updated"),
            "Ada's row must not reach Bob at all:\n{seen}"
        );
        let ids: Vec<String> = seen
            .lines()
            .filter_map(|l| l.strip_prefix("id: "))
            .map(|id| {
                id.trim()
                    .rsplit('-')
                    .next()
                    .expect("the seq half")
                    .to_string()
            })
            .collect();
        assert_eq!(
            ids,
            vec!["1".to_string(), "2".to_string()],
            "the ids must count what Bob was served; a jump here is the \
             fleet's frame rate on his wire:\n{seen}"
        );
    }

    /// An idle stream sends a comment line on the keep-alive interval, which
    /// is what holds the connection open through a phone's NAT, the reverse
    /// tunnel and any proxy in between. Production waits
    /// [`events_route::KEEPALIVE_INTERVAL`]; this asks for 50 ms and watches
    /// it arrive.
    #[tokio::test]
    async fn an_idle_stream_sends_a_heartbeat() {
        use crate::events::BroadcastEventBus;
        let bus = Arc::new(BroadcastEventBus::default());
        let addr = serve_with_events_every(&bus, std::time::Duration::from_millis(50)).await;
        let mut sse = SseConn::open(addr, Some("s3cret"), "").await;
        sse.wait_for("event: ready").await;
        // Nothing is emitted: what arrives next can only be the heartbeat.
        let seen = sse.wait_for(":\n\n").await.to_string();
        assert!(
            !seen.contains("event: session"),
            "no change was emitted; only a heartbeat may follow:\n{seen}"
        );
    }

    /// A stream is an in-flight request that never ends on its own, and
    /// axum's graceful shutdown waits for in-flight requests: an attached
    /// client must not hold a stopping hub open for its whole drain timeout.
    #[tokio::test]
    async fn a_stream_ends_when_the_server_stops() {
        use crate::events::BroadcastEventBus;
        let bus = Arc::new(BroadcastEventBus::default());
        let stop = CancellationToken::new();
        let (addr, _state) = serve_events_app(
            &bus,
            events_route::KEEPALIVE_INTERVAL,
            stop.child_token(),
            Arc::new(Mutex::new(Store::open_in_memory().unwrap())),
        )
        .await;
        let mut sse = SseConn::open(addr, Some("s3cret"), "").await;
        sse.wait_for("event: ready").await;
        stop.cancel();
        // The chunked body is terminated, promptly — no drain timeout.
        sse.wait_for("\r\n0\r\n\r\n").await;
    }

    /// `authorize` runs once, at connect; a stream then outlives it. So a
    /// paired client's stream re-checks the store and ends when its row stops
    /// being live — otherwise a revoked phone would keep receiving the whole
    /// fleet change feed until it chose to disconnect.
    #[tokio::test]
    async fn a_revoked_clients_stream_ends_at_the_next_heartbeat() {
        use crate::events::BroadcastEventBus;
        let bus = Arc::new(BroadcastEventBus::default());
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        {
            let s = store.lock().unwrap();
            s.insert_client_token("phone", &auth::sha256_hex("client-tok"), "full")
                .unwrap();
        }
        let (addr, state) = serve_events_app(
            &bus,
            std::time::Duration::from_millis(50),
            CancellationToken::new(),
            Arc::clone(&store),
        )
        .await;

        let mut sse = SseConn::open(addr, Some("client-tok"), "").await;
        sse.wait_for("event: ready").await;
        assert_eq!(state.active("client:phone"), 1, "the stream holds a slot");

        store.lock().unwrap().revoke_client_token("phone").unwrap();

        // The body ends — within a heartbeat, not when the device feels like
        // disconnecting.
        sse.wait_for("\r\n0\r\n\r\n").await;
        // …and the slot it held comes back.
        let freed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.active("client:phone") != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            freed.is_ok(),
            "the permit must be released when the stream ends"
        );
    }

    /// Review r04 K2: a per-host token's stream re-checks its token on every
    /// beat too. Rotating a host's token, which is how an operator answers a
    /// stolen one, ends a stream opened with the old token, as `agent/ws.rs`
    /// already does for an agent connection.
    #[tokio::test]
    async fn a_rotated_host_tokens_stream_ends_at_the_next_heartbeat() {
        use crate::events::BroadcastEventBus;
        let bus = Arc::new(BroadcastEventBus::default());
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        store
            .lock()
            .unwrap()
            .upsert_host_token("laptop", "host-tok")
            .unwrap();
        let (addr, _state) = serve_events_app(
            &bus,
            std::time::Duration::from_millis(50),
            CancellationToken::new(),
            Arc::clone(&store),
        )
        .await;

        // An unrelated beat first: the stream survives while the token holds.
        let mut sse = SseConn::open(addr, Some("host-tok"), "").await;
        sse.wait_for("event: ready").await;
        sse.wait_for(":\n\n").await;

        store
            .lock()
            .unwrap()
            .upsert_host_token("laptop", "rotated-tok")
            .unwrap();
        sse.wait_for("\r\n0\r\n\r\n").await;
    }

    /// Streams are capped per caller like the long-polling tools: the ninth
    /// concurrent one from the same token is refused, and told when to retry.
    #[tokio::test]
    async fn the_ninth_concurrent_stream_from_one_caller_is_refused() {
        use crate::events::BroadcastEventBus;
        let bus = Arc::new(BroadcastEventBus::default());
        // A short heartbeat, so the server writes to a dropped connection
        // soon enough for the test to observe the slot come back.
        let (addr, state) = serve_events_app(
            &bus,
            std::time::Duration::from_millis(50),
            CancellationToken::new(),
            Arc::new(Mutex::new(Store::open_in_memory().unwrap())),
        )
        .await;
        let mut held = Vec::new();
        for _ in 0..guard::MAX_LONG_POLLS_PER_CALLER {
            let mut c = SseConn::open(addr, Some("s3cret"), "").await;
            c.wait_for("event: ready").await;
            held.push(c);
        }
        let refused = raw_round_trip(addr, &get_events(Some("s3cret"), "")).await;
        assert!(
            refused.contains("429"),
            "expected 429 for the ninth stream:\n{refused}"
        );
        assert!(
            refused.to_ascii_lowercase().contains("retry-after: 1"),
            "a 429 must say when to come back:\n{refused}"
        );
        assert!(
            refused.contains(events_route::TOO_MANY_STREAMS),
            "expected the documented reason:\n{refused}"
        );
        assert_eq!(state.active("master"), guard::MAX_LONG_POLLS_PER_CALLER);

        // The third leg the cap rests on: axum drops the body when the client
        // goes away, which drops the permit — so hanging up frees a slot.
        held.pop();
        let freed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if state.active("master") < guard::MAX_LONG_POLLS_PER_CALLER {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(freed.is_ok(), "a hung-up stream must release its slot");
        let again = SseConn::open(addr, Some("s3cret"), "")
            .await
            .wait_for("event: ready")
            .await
            .to_string();
        assert!(
            again.contains("200 OK"),
            "the freed slot must be usable:\n{again}"
        );
    }

    /// The transitional `/hook?token=<master>` form is a desktop/loopback
    /// affordance only: a server with a Host allowlist (a public hub) refuses
    /// it like any request without a bearer header.
    #[tokio::test]
    async fn legacy_query_token_is_refused_when_an_allowlist_is_set() {
        let stop = r#"{"hook_event_name":"Stop","session_id":"no-such"}"#;
        let hook_q = |host: &str| {
            format!(
                "POST /hook?token=s3cret HTTP/1.1\r\nHost: {host}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{stop}",
                stop.len()
            )
        };

        let loopback = serve_real_tools().await;
        let r = raw_round_trip(loopback, &hook_q("127.0.0.1")).await;
        assert!(r.contains("204"), "empty allowlist accepts ?token=:\n{r}");

        let public = serve_real_tools_with(vec!["fleet.example.com".to_string()]).await;
        let r = raw_round_trip(public, &hook_q("fleet.example.com")).await;
        assert!(r.contains("401"), "public hub refuses ?token=:\n{r}");
        auth_bucket_refilled().await;
        let r = raw_round_trip(public, &hook_q("127.0.0.1")).await;
        assert!(r.contains("401"), "even over loopback:\n{r}");
    }

    /// A tool that fails in the service layer answers with a tool RESULT
    /// carrying `isError: true` and the `E_*` code, not a JSON-RPC error.
    #[tokio::test]
    async fn tools_call_failure_is_an_is_error_result() {
        let addr = serve_real_tools().await;
        let call = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"set_friendly_name","arguments":{"session_id":999999,"friendly_name":"x"}}}"#;
        let r = raw_round_trip(addr, &post_mcp(call)).await;
        assert!(r.contains("200 OK"), "tools/call:\n{r}");
        assert!(
            r.contains(r#""isError":true"#),
            "must be a tool result:\n{r}"
        );
        assert!(r.contains("E_NOTFOUND"), "code preserved:\n{r}");
        assert!(
            !r.contains(r#""error":{"#),
            "must not be a JSON-RPC error:\n{r}"
        );
    }

    /// On Linux every 127.0.0.0/8 address is loopback, so binding 127.0.0.2
    /// discriminates: the server must answer there and NOT on 127.0.0.1,
    /// which a listener that ignored the address (0.0.0.0) would.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn start_binds_the_requested_address() {
        let ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 2));
        // A port just free on 127.0.0.1, so a refusal there is the server's
        // doing, not a leftover listener's.
        let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let guards = McpGuards::new(Arc::new(|_| {}));
        let (shutdown, task) = start_with_handle(
            store,
            Arc::new(SshClient::new()),
            crate::cancel::CancellationRegistry::new(),
            Arc::new(crate::service::tunnel::TunnelSupervisor::new()),
            guards,
            ip,
            port,
            "tok".into(),
            vec![],
            None,
        )
        .await
        .expect("bind 127.0.0.2");
        tokio::net::TcpStream::connect((ip, port))
            .await
            .expect("the requested address accepts");
        let other = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await;
        assert_eq!(
            other.map(|_| ()).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::ConnectionRefused),
            "127.0.0.1:{port} must not be served"
        );
        shutdown.cancel();
        let _ = task.await;
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn start_binds_the_requested_address() {
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let guards = McpGuards::new(Arc::new(|_| {}));
        let shutdown = start(
            store,
            Arc::new(SshClient::new()),
            crate::cancel::CancellationRegistry::new(),
            Arc::new(crate::service::tunnel::TunnelSupervisor::new()),
            guards,
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            0, // any free port is fine: we only check the bind succeeds
            "tok".into(),
            vec![],
        )
        .await;
        assert!(shutdown.is_ok(), "{shutdown:?}");
        shutdown.unwrap().cancel();
    }
}
