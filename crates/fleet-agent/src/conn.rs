//! `run`: dial the hub, say hello, serve its frames, and dial again when the
//! connection goes.
//!
//! **Heartbeats follow the hub, not the design doc.** The design says the
//! agent "sends a heartbeat every 30 seconds"; the hub as built
//! (`fleet-core/src/agent/ws.rs`) sends the `ping` itself every
//! [`HEARTBEAT`], counts beats with nothing heard, and drops an agent after
//! two. So the agent never originates a heartbeat: it answers each `ping`
//! with a `pong`, and it counts the hub's silence the same way — beats with no
//! frame at all — to notice a hub that has gone without closing the socket.
//!
//! **Frame sizes follow the hub too.** The hub sends each message as ONE
//! WebSocket frame and admits frames up to `fleet_proto::MAX_FRAME_BYTES`
//! (~267 MiB, a 200 MiB transcript after base64), so the agent's socket
//! accepts frames and messages that large. An inbound frame is decoded against
//! that ceiling: unlike the hub, the agent has no request of its own to size
//! an inbound budget from — every hub frame is a request. What the agent does
//! size is what it SENDS: each `result` is truncated to
//! `fleet_proto::result_stream_limits(cap_bytes)` and encoded within
//! `fleet_proto::result_budget(cap_bytes)`, the same number the hub decodes it
//! against.

use crate::exec::{self, ExecRequest, SeenIds};
use fleet_proto::backoff::{jitter, Backoff};
use fleet_proto::{
    decode_b64, decode_hub_frame_lenient, encode_agent_frame, encode_agent_frame_within,
    encode_b64, judge_proto, result_budget, result_stream_limits, AgentFrame, Decoded, HubFrame,
    HEARTBEAT, MAX_FRAME_BYTES, VERSION_REFUSED_CLOSE_CODE,
};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;

/// Beats in a row with nothing from the hub before the agent gives up on the
/// connection and dials again. One more than the hub's own two: the hub pings
/// every beat, so silence this long means the hub is gone, and the margin
/// keeps the agent from dropping a connection the hub still considers live.
pub const SILENT_BEATS: u32 = 3;

/// The first reconnect delay's ceiling, doubled per failed attempt…
pub const BACKOFF_BASE: Duration = Duration::from_secs(1);
/// …up to this.
pub const BACKOFF_CAP: Duration = Duration::from_secs(60);

/// How long a dial (TCP, TLS and the upgrade) may take before it is abandoned
/// and retried.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(20);

/// How the agent's `STATUS=` line starts while it is connected — what
/// `status` looks for.
pub const CONNECTED: &str = "connected to";

/// Any stream a WebSocket can run over: plain TCP, or TLS on top of it.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// The dialled socket.
pub type Socket = WebSocketStream<Box<dyn Io>>;

/// Where the hub is, as a WebSocket URL ending in `/agent`.
///
/// The parsing, the host/port/TLS answers and the loopback rule are
/// [`fleet_proto::net`]'s, shared with the hub and the desktop. What stays
/// here is the agent's own policy — a plain hub needs `--insecure` and must
/// be loopback — and the `/agent` path the dial actually uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    url: String,
    at: fleet_proto::net::Endpoint,
}

impl Endpoint {
    /// Accepts the hub's public URL (`https://hub.example`) or its WebSocket
    /// URL (`wss://hub.example/agent`). A plain `http://`/`ws://` hub is
    /// refused unless `insecure`: the token would cross the network in clear.
    pub fn parse(hub: &str, insecure: bool) -> Result<Self, String> {
        let at = fleet_proto::net::Endpoint::parse(hub).map_err(|why| {
            format!("{hub:?} is not a hub URL (expected https://host[:port][/path]): {why}")
        })?;
        if !at.is_tls() {
            if !insecure {
                return Err(format!(
                    "refusing the plain {}:// hub {hub}: this host's token would cross \
                     the network in clear. Use https://, or pass --insecure for a loopback test",
                    at.scheme()
                ));
            }
            if !at.is_loopback() {
                return Err(format!(
                    "refusing the plain hub {hub}: --insecure is for a loopback test only, and \
                     {} is not loopback. Use https://",
                    at.host()
                ));
            }
        }
        let mut path = at.path().to_string();
        if !path.ends_with("/agent") {
            path.push_str("/agent");
        }
        Ok(Self {
            // `authority_as_written`, NOT the canonical one: this string
            // becomes the `Host` header, a hub matches `allowed_hosts`
            // against it exactly, and an operator who wrote
            // `--public-url https://hub:443` has `hub:443` in that list. The
            // desktop sends the canonical form and always has; these two
            // callers must each keep the form they shipped with.
            url: format!(
                "{}://{}{path}",
                at.scheme().websocket(),
                at.authority_as_written()
            ),
            at,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn is_tls(&self) -> bool {
        self.at.is_tls()
    }

    /// Unbracketed, so an IPv6 literal resolves and parses as a TLS name.
    pub fn host(&self) -> &str {
        self.at.host()
    }

    pub fn port(&self) -> u16 {
        self.at.port()
    }

    /// The `Host` header for a plain HTTP request to the hub: the same
    /// authority, spelled the same way, as the WebSocket dial sends.
    pub fn authority(&self) -> &str {
        self.at.authority_as_written()
    }

    /// The hub's `/hook` path: the dial path with `/agent` replaced, so a hub
    /// mounted under a prefix keeps it.
    pub fn hook_path(&self) -> String {
        let path = self.at.path();
        format!("{}/hook", path.strip_suffix("/agent").unwrap_or(path))
    }
}

/// Why a dial did not produce a socket.
#[derive(Debug)]
pub enum DialError {
    /// The hub answered the upgrade with an HTTP error — a bad or revoked
    /// token (401), or a token that is not allowed to be an agent (403).
    Refused { status: u16, body: String },
    /// Anything else: DNS, TCP, TLS, a malformed handshake.
    Failed(String),
}

impl std::fmt::Display for DialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { status, body } if body.is_empty() => write!(f, "hub refused: {status}"),
            Self::Refused { status, body } => write!(f, "hub refused: {status}: {body}"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// How to reach the hub: where, as whom, and whom to trust.
pub struct Dialer {
    endpoint: Endpoint,
    token: String,
    tls: Option<tokio_rustls::TlsConnector>,
    /// An HTTP proxy to `CONNECT` through ([`crate::proxy`]), or none.
    proxy: Option<crate::proxy::Proxy>,
}

impl Dialer {
    /// `ca_file` replaces the host's system roots, for a hub with a private CA.
    pub fn new(endpoint: Endpoint, token: String, ca_file: Option<&Path>) -> Result<Self, String> {
        let tls = if endpoint.is_tls() {
            Some(tls_connector(ca_file)?)
        } else {
            None
        };
        Ok(Self {
            endpoint,
            token,
            tls,
            proxy: None,
        })
    }

    /// Reach the hub through `proxy` (an `http://` proxy, `CONNECT`).
    pub fn with_proxy(mut self, proxy: Option<crate::proxy::Proxy>) -> Self {
        self.proxy = proxy;
        self
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub async fn dial(&self) -> Result<Socket, DialError> {
        match tokio::time::timeout(DIAL_TIMEOUT, self.dial_once()).await {
            Ok(result) => result,
            Err(_) => Err(DialError::Failed(format!(
                "no answer from {} within {}s",
                self.endpoint.url(),
                DIAL_TIMEOUT.as_secs()
            ))),
        }
    }

    async fn dial_once(&self) -> Result<Socket, DialError> {
        let ep = &self.endpoint;
        let io = self.connect_io().await?;
        let mut request = ep
            .url()
            .into_client_request()
            .map_err(|e| DialError::Failed(format!("{}: {e}", ep.url())))?;
        let bearer = format!("Bearer {}", self.token)
            .parse()
            .map_err(|_| DialError::Failed("the token cannot be sent as a header".into()))?;
        request.headers_mut().insert("authorization", bearer);
        match tokio_tungstenite::client_async_with_config(request, io, Some(socket_config())).await
        {
            Ok((ws, _)) => Ok(ws),
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Err(DialError::Refused {
                status: resp.status().as_u16(),
                body: resp
                    .body()
                    .as_deref()
                    .map(|b| {
                        fleet_proto::sanitize_for_log(
                            String::from_utf8_lossy(b).trim(),
                            REFUSAL_BODY_LOG_MAX,
                        )
                    })
                    .unwrap_or_default(),
            }),
            Err(e) => Err(DialError::Failed(format!("{}: {e}", ep.url()))),
        }
    }

    /// A fresh TCP (and, for an `https`/`wss` hub, TLS) stream to the hub —
    /// the same host, port and trust the WebSocket dial uses. The hook relay
    /// (`crate::hook_relay`) sends its one HTTP request per hook over one.
    pub(crate) async fn connect_io(&self) -> Result<Box<dyn Io>, DialError> {
        let ep = &self.endpoint;
        let tcp = match &self.proxy {
            Some(proxy) => proxy
                .tunnel(ep.host(), ep.port())
                .await
                .map_err(DialError::Failed)?,
            None => tokio::net::TcpStream::connect((ep.host(), ep.port()))
                .await
                .map_err(|e| DialError::Failed(format!("{}:{}: {e}", ep.host(), ep.port())))?,
        };
        let _ = tcp.set_nodelay(true);
        let io: Box<dyn Io> = match &self.tls {
            None => Box::new(tcp),
            Some(tls) => {
                let name = rustls_pki_types::ServerName::try_from(ep.host().to_string())
                    .map_err(|e| DialError::Failed(format!("{}: {e}", ep.host())))?;
                let stream = tls
                    .connect(name, tcp)
                    .await
                    .map_err(|e| DialError::Failed(format!("TLS with {}: {e}", ep.host())))?;
                Box::new(stream)
            }
        };
        Ok(io)
    }
}

/// The hub writes a whole message as one frame, up to the protocol ceiling,
/// so both of tungstenite's limits have to admit it (its frame default is
/// 16 MiB, which would refuse any transcript bigger than that).
fn socket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_BYTES))
        .max_frame_size(Some(MAX_FRAME_BYTES))
}

/// Where the host keeps its CA bundle. `SSL_CERT_FILE` first, as OpenSSL
/// honours it; then the usual places, Debian/Ubuntu, Fedora/RHEL, Alpine and
/// macOS, openSUSE.
const CA_BUNDLES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
    "/etc/ssl/ca-bundle.pem",
];

/// A TLS client trusting `ca_file`, or else the host's own CA bundle. The
/// host's bundle rather than a root list compiled in: it is what the operator
/// already maintains, and it adds no crate to the build.
fn tls_connector(ca_file: Option<&Path>) -> Result<tokio_rustls::TlsConnector, String> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::CertificateDer;
    use tokio_rustls::rustls;

    let bundle = match ca_file {
        Some(path) => path.to_path_buf(),
        None => std::env::var_os("SSL_CERT_FILE")
            .map(PathBuf::from)
            .or_else(|| CA_BUNDLES.iter().map(PathBuf::from).find(|p| p.is_file()))
            .ok_or("no system CA bundle found; pass --ca-file with the hub's CA")?,
    };
    let mut roots = rustls::RootCertStore::empty();
    let certs =
        CertificateDer::pem_file_iter(&bundle).map_err(|e| format!("{}: {e}", bundle.display()))?;
    for cert in certs {
        let cert = cert.map_err(|e| format!("{}: {e}", bundle.display()))?;
        // One unusable certificate in a system bundle is not a reason to
        // trust none of the others.
        let _ = roots.add(cert);
    }
    if roots.is_empty() {
        return Err(format!("{}: no usable certificate in it", bundle.display()));
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
}

/// What a connection shares with the next one: the ids already seen, so a
/// frame replayed onto a new connection is refused too, and the concurrency
/// ceiling.
pub struct Agent {
    seen: Mutex<SeenIds>,
    slots: Arc<Semaphore>,
    home: Option<PathBuf>,
    /// Set once by [`Agent::stop`]; every child listens for it.
    stopping: tokio::sync::watch::Sender<bool>,
    /// How many `exec`s are running or queued, so `stop` knows when the
    /// last child is gone.
    running: tokio::sync::watch::Sender<usize>,
    /// `config.report_errors` (`run`, via [`Agent::with_report_errors`]).
    /// Gates the heartbeat flush in `serve` only — `crate::report::ring()`
    /// fills from the installed layer regardless.
    pub report_errors: bool,
    /// The port the hook relay bound (`crate::hook_relay`), told to the hub in
    /// every `hello`. Unset while there is no relay.
    hook_port: std::sync::OnceLock<u16>,
    /// Where to record the alias the hub's `welcome` names (`$HOME`, set by
    /// `run`), and the hub URL to record beside it. Unset in tests, so a
    /// test agent never writes into a real home.
    identity: std::sync::OnceLock<(PathBuf, String)>,
}

/// One `exec` counted in [`Agent::running`] for as long as it lives.
struct Running(Arc<Agent>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.send_modify(|n| *n = n.saturating_sub(1));
    }
}

impl Agent {
    /// `home` is where children start and relative uploads land — `$HOME`,
    /// the directory an ssh remote command starts in. `report_errors` is on.
    pub fn new(home: Option<PathBuf>, concurrency: usize) -> Arc<Self> {
        Self::with_report_errors(home, concurrency, true)
    }

    /// [`Agent::new`], with an explicit `report_errors` — how `run` wires in
    /// `config.report_errors`.
    pub fn with_report_errors(
        home: Option<PathBuf>,
        concurrency: usize,
        report_errors: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(SeenIds::new(exec::SEEN_IDS)),
            slots: Arc::new(Semaphore::new(concurrency.max(1))),
            home,
            stopping: tokio::sync::watch::Sender::new(false),
            running: tokio::sync::watch::Sender::new(0),
            report_errors,
            hook_port: std::sync::OnceLock::new(),
            identity: std::sync::OnceLock::new(),
        })
    }

    /// Record the alias each `welcome` names in `home`'s identity file
    /// ([`fleet_proto::identity`]), beside `hub`. Set once.
    pub fn set_identity_home(&self, home: PathBuf, hub: String) {
        let _ = self.identity.set((home, hub));
    }

    /// Write the identity file for `alias`, if this agent keeps one and the
    /// file does not already say so. Best effort: a failure is logged, never
    /// fatal — it only costs a desktop on this machine its local attach.
    fn record_identity(&self, alias: &str) {
        let Some((home, hub)) = self.identity.get() else {
            return;
        };
        let id = fleet_proto::identity::LocalIdentity {
            host_alias: alias.to_string(),
            hub: hub.clone(),
        };
        if fleet_proto::identity::read(home).as_ref() == Some(&id) {
            return;
        }
        match fleet_proto::identity::write(home, &id) {
            Ok(()) => tracing::info!(alias, "[agent] recorded this machine's hub alias"),
            Err(e) => tracing::warn!(
                alias = %fleet_proto::sanitize_for_log(alias, 64),
                error = %e,
                "[agent] could not record this machine's hub alias"
            ),
        }
    }

    /// Record the port the hook relay bound, so every later `hello` carries
    /// it. Set once; a second call is ignored.
    pub fn set_hook_port(&self, port: u16) {
        let _ = self.hook_port.set(port);
    }

    /// Resolves once [`Agent::stop`] has been called.
    fn stopped(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut rx = self.stopping.subscribe();
        async move {
            let _ = rx.wait_for(|s| *s).await;
        }
    }

    /// Stop: kill every child this agent is running, refuse new ones, and
    /// return once they are gone.
    ///
    /// `fleet-agent run` calls this on SIGTERM. The unit's `KillMode=process`
    /// has systemd signal only the agent — so the tmux servers it started,
    /// which `setsid` out of every child's process group, survive a restart
    /// — which means that without this, a running child would be orphaned
    /// with nothing left to enforce its timeout.
    pub async fn stop(&self) {
        self.stopping.send_replace(true);
        let mut running = self.running.subscribe();
        let _ = running.wait_for(|n| *n == 0).await;
    }

    /// [`Agent::stop`] for a caller that cannot await (the self-update's
    /// `exec`, review w32-3): at most `wait`. `false` when something was
    /// still running at the end of it. Call from a thread that may block.
    pub fn stop_blocking(&self, wait: Duration) -> bool {
        self.stopping.send_replace(true);
        let until = std::time::Instant::now() + wait;
        loop {
            if *self.running.borrow() == 0 {
                return true;
            }
            if std::time::Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Take requests again after a stop whose restart did not happen (a
    /// failed `exec`): without it the agent would refuse every command for
    /// the rest of its life.
    pub fn resume(&self) {
        self.stopping.send_replace(false);
    }

    /// `false` for an id this agent has already been sent.
    fn first_sight(&self, id: &str) -> bool {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id)
    }
}

/// Where a connection's beats come from. Silence is COUNTED in beats, the way
/// the hub counts it, so a test fires them by hand instead of waiting.
pub enum Beats {
    Every(Duration),
    /// One beat per message; the agent answers each on its `oneshot` with
    /// whether the connection survived it.
    Manual(mpsc::UnboundedReceiver<oneshot::Sender<bool>>),
    /// [`Beats::Manual`] whose beats also say what the wall clock reads at
    /// them, so a test can drive the suspend check (review w50-6).
    ManualAt(mpsc::UnboundedReceiver<(std::time::SystemTime, oneshot::Sender<bool>)>),
}

impl Beats {
    /// The production source: one beat per [`HEARTBEAT`].
    pub fn heartbeat() -> Self {
        Beats::Every(HEARTBEAT)
    }

    fn ticker(self) -> Ticker {
        match self {
            Beats::Every(every) => {
                let mut i = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
                i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                Ticker::Every(i)
            }
            Beats::Manual(rx) => Ticker::Manual(rx),
            Beats::ManualAt(rx) => Ticker::ManualAt(rx),
        }
    }
}

enum Ticker {
    Every(tokio::time::Interval),
    Manual(mpsc::UnboundedReceiver<oneshot::Sender<bool>>),
    ManualAt(mpsc::UnboundedReceiver<(std::time::SystemTime, oneshot::Sender<bool>)>),
}

impl Ticker {
    /// The next beat, where to report the verdict on it, if anywhere, and
    /// the wall clock at it (`None`: read it now).
    async fn tick(&mut self) -> (Option<oneshot::Sender<bool>>, Option<std::time::SystemTime>) {
        match self {
            Ticker::Every(i) => {
                i.tick().await;
                (None, None)
            }
            Ticker::Manual(rx) => match rx.recv().await {
                Some(ack) => (Some(ack), None),
                None => std::future::pending().await,
            },
            Ticker::ManualAt(rx) => match rx.recv().await {
                Some((at, ack)) => (Some(ack), Some(at)),
                None => std::future::pending().await,
            },
        }
    }
}

/// Why a connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEnd {
    /// The hub closed it, or the socket went.
    Closed(String),
    /// [`SILENT_BEATS`] beats with nothing from the hub.
    HubSilent,
    /// A beat came long after the last one: this machine was asleep, and
    /// the hub has dropped the connection meanwhile (review w23-3: this
    /// used to read as `HubSilent`, which sent the operator looking at the
    /// hub or the network).
    Suspended,
    /// The hub sent something that is not a hub frame; the agent closed it.
    Protocol(String),
    /// Either side's protocol version was out of the other's range — the
    /// hub's close carried [`fleet_proto::VERSION_REFUSED_CLOSE_CODE`], or
    /// this agent found the hub's own `welcome.proto` out of ITS range and
    /// closed first. `run_with` reads this to back off at the maximum
    /// interval instead of the normal growing sequence: nothing on either
    /// end fixes itself by retrying sooner.
    VersionRefused(String),
    /// The hub closed it with [`fleet_proto::SUPERSEDED_CLOSE_CODE`]: another
    /// agent connected with this host's token. `run_with` backs off at the
    /// maximum interval, as for a version refusal, so two agents sharing a
    /// token stop replacing each other every second.
    Superseded(String),
}

impl std::fmt::Display for SessionEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed(why) => write!(f, "connection closed: {why}"),
            Self::HubSilent => write!(f, "nothing from the hub for {SILENT_BEATS} heartbeats"),
            Self::Suspended => write!(f, "this machine was asleep; reconnecting"),
            Self::Protocol(why) => write!(f, "the hub broke the protocol: {why}"),
            Self::VersionRefused(why) => write!(f, "protocol version refused: {why}"),
            Self::Superseded(why) => write!(
                f,
                "replaced by another agent ({why}); is a second agent installed with this host's token?"
            ),
        }
    }
}

/// How a connection went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    pub end: SessionEnd,
    /// The hub sent at least one frame — it accepted this agent — so the next
    /// dial starts the backoff over.
    pub heard_any: bool,
}

/// This process's `hello.instance`: the same on every dial of one process,
/// different for any other. The hub tells a redial of this agent from a
/// second agent on the same token by it (review w32-5). Start time and pid:
/// a cloned VM or a second service on the machine differs in one of them.
fn instance_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{:x}-{nanos:x}", std::process::id())
    })
}

/// What the writer task sends.
enum Out {
    Frame(String),
    /// A frame of request `id`'s chunked answer: always the bulk lane, the
    /// final `result` (`last`) included, so no piece overtakes another.
    Bulk {
        id: String,
        text: String,
        last: bool,
    },
    /// The hub gave up on request `id`: what is still queued of its chunked
    /// answer is not sent ([`Lanes::drop_answer`]).
    Drop(String),
    /// Write a WebSocket ping: a beat passed with nothing from the hub
    /// ([`serve`]'s beat arm).
    Probe,
    /// Close the socket with this code and reason, and stop.
    Close(CloseCode, String),
}

/// Each in-flight `exec`'s cancel handle. Removing an entry and firing it,
/// or dropping it, kills that child.
type InFlight = Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>;

/// Say hello and serve one connection until it ends. Children still running
/// when it ends are killed: their answers have nowhere to go. (A stop of the
/// whole agent drops this future instead; the children it kills then answer
/// nothing, see the exec task.)
///
/// Reading and writing are separate tasks, like the hub's: a single loop that
/// did both in turn could deadlock against a hub built the same way the moment
/// both had a large frame to send.
pub async fn serve<S>(ws: WebSocketStream<S>, agent: &Arc<Agent>, beats: Beats) -> Served
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_with(ws, agent, beats, || {}).await
}

/// [`serve`], calling `on_welcome` once, when the hub's compatible `welcome`
/// arrives: only then has the hub registered this agent (review w32-6). The
/// upgrade alone says nothing: a hub that never welcomes, or one stalled
/// before it registers the hello, also upgrades.
pub async fn serve_with<S, W>(
    ws: WebSocketStream<S>,
    agent: &Arc<Agent>,
    beats: Beats,
    on_welcome: W,
) -> Served
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    W: FnOnce(),
{
    let mut on_welcome = Some(on_welcome);
    let (mut sink, mut stream) = ws.split();
    let hello = AgentFrame::Hello {
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
        host_name: host_name(),
        os: std::env::consts::OS.to_string(),
        proto: fleet_proto::PROTO_VERSION,
        hook_port: agent.hook_port.get().copied(),
        instance: Some(instance_id().to_string()),
    };
    let hello = encode_agent_frame(&hello).expect("a hello is three short strings and a number");
    if let Err(e) = sink.send(Message::Text(hello.into())).await {
        return Served {
            end: SessionEnd::Closed(format!("before hello: {e}")),
            heard_any: false,
        };
    }

    let (out, out_rx) = mpsc::unbounded_channel();
    let mut writer = tokio::spawn(write_loop(sink, out_rx));
    let inflight: InFlight = Arc::default();
    let mut ticker = beats.ticker();
    let mut missed = 0;
    let mut heard = false;
    let mut heard_any = false;
    // The wall clock of the previous beat: the beat timer runs on the
    // monotonic clock, which stands still while the machine is suspended.
    let mut last_beat = std::time::SystemTime::now();
    // Bounded, sanitised tracking of unknown frame kinds on this connection
    // — see `fleet_proto::UnknownKinds`'s doc.
    let mut unknown_kinds = fleet_proto::UnknownKinds::new();
    // Nothing else the hub sends is acted on until a compatible `welcome`
    // arrives. A hub built before this protocol version exists sends no
    // `welcome` at all — nothing about the connection stops it from sending
    // a command straight after accepting `hello`, the way every hub did
    // before this change — so seeing `hello` answered at the WebSocket
    // layer is not enough to trust anything the hub sends next. Anything
    // else arriving first, or nothing at all within one heartbeat (below),
    // ends the session exactly as an out-of-range `welcome.proto` would:
    // `SessionEnd::VersionRefused`, which `run_with` backs off on at the
    // maximum interval instead of dialling this hub again right away.
    let mut welcomed = false;
    // The hub's `welcome.proto`, and the pieces of chunked uploads (proto 2)
    // until their final `upload`.
    let mut link = Link::default();
    // Reports drained from the ring that did not fit the last frame. Consumed
    // before the ring on the next beat, so order is preserved: a `report`
    // frame is bounded by `REPORT_FRAME_BYTES`, not by `FRAME_BATCH_MAX`
    // alone, and what a beat cannot send it keeps rather than drops.
    let mut carry: VecDeque<fleet_proto::report::Report> = VecDeque::new();

    let end = loop {
        tokio::select! {
            // A frame already waiting is read before a beat is judged, so an
            // answer that raced its beat still counts.
            biased;
            msg = stream.next() => {
                let msg = match msg {
                    None => break SessionEnd::Closed("the hub went away".into()),
                    Some(Err(e)) => break SessionEnd::Closed(e.to_string()),
                    Some(Ok(msg)) => msg,
                };
                heard = true;
                heard_any = true;
                match msg {
                    // Lenient: an unknown `kind` is skipped, not fatal — see
                    // the crate doc. `welcome` is judged here, not in
                    // `handle`, because a refusal has to END this loop, which
                    // a plain function cannot do.
                    Message::Text(text) => match decode_hub_frame_lenient(&text) {
                        Ok(Decoded::Frame(HubFrame::Welcome {
                            hub_version,
                            proto,
                            host_alias,
                        })) => {
                            // A hub AHEAD of this agent is not refused: it
                            // already judged our `hello.proto` and admitted
                            // it, so it speaks ours on this connection. Only
                            // a hub too old for us (below our window) ends
                            // it. Refusing ahead locked every proto-1 agent
                            // out of the first proto-2 hub, with no way back
                            // but a hand install on each host.
                            if let Some(reason) = judge_proto(proto.min(fleet_proto::PROTO_VERSION))
                                .refusal_reason("fleet-agent", "the hub")
                            {
                                break SessionEnd::VersionRefused(reason);
                            }
                            welcomed = true;
                            if let Some(say) = on_welcome.take() {
                                say();
                            }
                            link.hub_proto = proto.min(fleet_proto::PROTO_VERSION);
                            let hub_version = sanitized_hub_version(&hub_version);
                            tracing::info!(
                                hub_version, proto, "[agent] hub protocol compatible"
                            );
                            if let Some(alias) = host_alias.as_deref() {
                                agent.record_identity(alias);
                            }
                        }
                        // Anything else at all, before a compatible welcome:
                        // this hub either predates the protocol entirely (no
                        // welcome coming, ever) or is not behaving like one
                        // that does — either way, nothing it sends is acted
                        // on until that is resolved.
                        Ok(_) if !welcomed => {
                            break SessionEnd::VersionRefused(no_welcome_reason());
                        }
                        Ok(Decoded::Frame(frame)) => {
                            handle(frame, agent, &out, &inflight, &mut link)
                        }
                        Ok(Decoded::Unknown { kind }) => {
                            match unknown_kinds.record(&kind) {
                                fleet_proto::UnknownKindAction::LogOnce(kind) => {
                                    tracing::warn!(kind, "[agent] unknown frame kind; skipping");
                                }
                                fleet_proto::UnknownKindAction::Silent => {}
                                // Unlike the hub (which is exposed to any
                                // agent holding a valid host token, and
                                // closes past this same cap), the agent
                                // trusts the one hub it was configured to
                                // dial: dropping that connection over noisy
                                // unknown kinds would be more disruptive
                                // than the risk it guards against, so here
                                // it only stops logging, never disconnects.
                                fleet_proto::UnknownKindAction::LogCapReached => {
                                    tracing::warn!(
                                        "[agent] too many distinct unknown frame kinds; no longer logging them"
                                    );
                                }
                            }
                        }
                        Err(e) => break SessionEnd::Protocol(e.to_string()),
                    },
                    Message::Binary(_) => {
                        break SessionEnd::Protocol("a binary frame on a text protocol".into())
                    }
                    Message::Close(frame) => break close_end(frame),
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                }
            }
            (ack, at) = ticker.tick() => {
                if !welcomed {
                    // One heartbeat with no welcome at all: this hub is not
                    // going to send one. Treated the same as an
                    // out-of-range one, not `HubSilent` — the fix is a hub
                    // upgrade, not a network problem, and `run_with` must
                    // back off accordingly.
                    if let Some(ack) = ack {
                        let _ = ack.send(false);
                    }
                    break SessionEnd::VersionRefused(no_welcome_timeout_reason());
                }
                // A beat that comes more than two heartbeats of wall clock
                // after the last one means this process did not run in
                // between (a closed lid): the hub dropped the connection
                // after its own two silent beats and its kernel forgot the
                // socket, but nothing here says so, and three more beats of
                // awake time passed before the redial (review w14-1).
                let now = at.unwrap_or_else(std::time::SystemTime::now);
                let slept = now
                    .duration_since(std::mem::replace(&mut last_beat, now))
                    .is_ok_and(beat_gap_means_suspended);
                missed = if std::mem::take(&mut heard) { 0 } else { missed + 1 };
                let alive = missed < SILENT_BEATS && !slept;
                // A silent beat: write something. The agent otherwise only
                // answers, so a socket whose far end is gone (a path that
                // changed with no RST) never errs; a ping provokes the RST
                // that ends the read at once, and a live hub's pong counts
                // as heard.
                if alive && missed > 0 {
                    let _ = out.send(Out::Probe);
                }
                if let Some(ack) = ack {
                    let _ = ack.send(alive);
                }
                if alive && welcomed && agent.report_errors {
                    if let Some(text) = next_report_frame(&mut carry) {
                        let _ = out.send(Out::Frame(text));
                    }
                }
                if !alive {
                    break if slept {
                        SessionEnd::Suspended
                    } else {
                        SessionEnd::HubSilent
                    };
                }
            }
        }
    };

    // Every child of this connection is killed: dropping its cancel handle
    // is what does it.
    inflight.lock().unwrap_or_else(|e| e.into_inner()).clear();
    match &end {
        SessionEnd::Closed(_) | SessionEnd::Superseded(_) => writer.abort(),
        SessionEnd::HubSilent
        | SessionEnd::Suspended
        | SessionEnd::Protocol(_)
        | SessionEnd::VersionRefused(_) => {
            let code = match &end {
                SessionEnd::VersionRefused(_) => CloseCode::from(VERSION_REFUSED_CLOSE_CODE),
                _ => CloseCode::Policy,
            };
            let _ = out.send(Out::Close(code, end.to_string()));
            // Bounded: a hub that stopped reading must not hold this here.
            if tokio::time::timeout(Duration::from_secs(5), &mut writer)
                .await
                .is_err()
            {
                writer.abort();
            }
        }
    }
    Served { end, heard_any }
}

/// The next `report` frame to send, if there is anything to send: `carry`
/// first (what the previous beat could not fit), then the ring, in order.
///
/// The frame is encoded against [`REPORT_FRAME_BYTES`], not
/// [`MAX_FRAME_BYTES`]: the hub decodes an agent frame against the allowance
/// of whatever it has in flight, which on an idle connection is its
/// 64 KiB floor, and a frame past that allowance is not truncated — the hub
/// closes the connection. So a batch that does not fit sheds its last report
/// back onto the front of `carry` and is encoded again; the shed reports go
/// out on the following beats, in order. The sender's `dropped` count rides
/// on the first frame that goes out.
///
/// [`REPORT_FRAME_BYTES`]: fleet_proto::report::REPORT_FRAME_BYTES
fn next_report_frame(carry: &mut VecDeque<fleet_proto::report::Report>) -> Option<String> {
    use fleet_proto::report::{Report, FRAME_BATCH_MAX, REPORT_FRAME_BYTES};

    let room = FRAME_BATCH_MAX.saturating_sub(carry.len());
    let drained = crate::report::ring().drain(room);
    let dropped = drained.dropped;
    let mut reports: Vec<Report> = carry.drain(..).chain(drained.reports).collect();

    loop {
        if reports.is_empty() && dropped == 0 {
            return None;
        }
        let frame = AgentFrame::Report { reports, dropped };
        match encode_agent_frame_within(&frame, REPORT_FRAME_BYTES) {
            Ok(text) => return Some(text),
            Err(e) => {
                let AgentFrame::Report { reports: back, .. } = frame else {
                    unreachable!("the frame was just built as a Report")
                };
                reports = back;
                match reports.pop() {
                    // Shed one and try again; it goes out on the next beat.
                    Some(last) if !reports.is_empty() => carry.push_front(last),
                    // A single report that does not fit — only reachable if
                    // the caps ever stop agreeing. Dropped, once, loudly.
                    Some(last) => tracing::warn!(
                        error = %e,
                        component = %last.component,
                        "[agent] one report does not fit a report frame; dropped"
                    ),
                    None => return None,
                }
            }
        }
    }
}

/// What a WebSocket close means for this connection: a version refusal (the
/// hub's [`VERSION_REFUSED_CLOSE_CODE`]) is told apart from every other
/// close by its CODE, never by parsing the reason text — the reason is
/// carried through either way, for the log line.
///
/// The reason is hub-controlled text that `run_with` puts straight into a
/// `tracing::error!`/`warn!`, so it is neutralised first, exactly as an
/// unknown frame `kind` already is: a newline or an ANSI escape in it must
/// not be able to forge a journald line.
fn close_end(frame: Option<CloseFrame>) -> SessionEnd {
    let reason = |f: &CloseFrame| fleet_proto::sanitize_for_log(&f.reason, CLOSE_REASON_MAX);
    match frame {
        Some(f) if u16::from(f.code) == VERSION_REFUSED_CLOSE_CODE => {
            SessionEnd::VersionRefused(reason(&f))
        }
        Some(f) if u16::from(f.code) == fleet_proto::SUPERSEDED_CLOSE_CODE => {
            SessionEnd::Superseded(reason(&f))
        }
        Some(f) if !f.reason.is_empty() => SessionEnd::Closed(reason(&f)),
        _ => SessionEnd::Closed("the hub closed it".into()),
    }
}

/// The most a WebSocket close frame's reason may carry, per RFC 6455.
const CLOSE_REASON_MAX: usize = 123;

/// The most of a refused dial's HTTP body kept for the log line and the
/// systemd `STATUS=`. The body is whatever the hub (or a proxy in front of
/// it) answered the upgrade with, so it gets the close reason's treatment:
/// bounded, and no control or bidi characters to forge journal lines with.
const REFUSAL_BODY_LOG_MAX: usize = 256;

/// The most of the hub's `hub_version` [`sanitize_for_log`] keeps for the
/// "hub protocol compatible" log line. Generous next to a real build string
/// (e.g. `"0.2.24"`), bounded all the same because it is the hub's own text.
///
/// [`sanitize_for_log`]: fleet_proto::sanitize_for_log
const HUB_VERSION_LOG_MAX: usize = 64;

/// `hub_version` is the hub's own free-form build string, unverified past
/// being valid UTF-8 — neutralised before it reaches the "hub protocol
/// compatible" log line, the same treatment the close reason and an unknown
/// `kind` already get. Split out, like [`close_end`], so it is testable
/// without driving the async `serve` loop.
fn sanitized_hub_version(hub_version: &str) -> String {
    fleet_proto::sanitize_for_log(hub_version, HUB_VERSION_LOG_MAX)
}

/// Why the connection ends when the hub sends something other than
/// `welcome` before ever sending one.
fn no_welcome_reason() -> String {
    format!(
        "this hub sent no welcome — it predates protocol v{}; update the hub",
        fleet_proto::MIN_SUPPORTED_PROTO
    )
}

/// Why the connection ends when a whole heartbeat passes with no `welcome`
/// at all.
fn no_welcome_timeout_reason() -> String {
    format!(
        "no welcome within one heartbeat — this hub predates protocol v{}; update the hub",
        fleet_proto::MIN_SUPPORTED_PROTO
    )
}

/// A frame at or under this many bytes rides the small lane of the writer
/// ([`Lanes`]): pongs, reports, an exec's ordinary result.
pub(crate) const SMALL_FRAME_BYTES: usize = 64 * 1024;

/// The writer's two lanes. Every frame used to go out in the order it was
/// queued, through one writer: a pong, or a probe's few-KB result, queued
/// behind a transcript read of tens of MB waited for all of it to cross a
/// slow uplink — long enough, at two missed 30 s heartbeats, for the hub to
/// drop a healthy link. Small frames now go first; big ones keep their own
/// order. Reordering is safe: the hub pairs a `result` with its request by
/// `id`, and a `pong` and a `report` answer nothing in sequence. A frame
/// already being written still finishes — splitting one needs the chunked
/// protocol (device-communication analysis, phase 4 item 13).
#[derive(Default)]
pub(crate) struct Lanes {
    small: VecDeque<String>,
    bulk: VecDeque<BulkFrame>,
    /// Chunks already handed to the socket, by the id of a chunked answer
    /// whose final frame is still queued.
    sent_chunks: HashMap<String, u32>,
    /// A WebSocket ping is owed ([`Out::Probe`]).
    probe: bool,
    close: Option<(CloseCode, String)>,
}

/// One frame of the bulk lane; `answer` is `(id, last)` for a frame of a
/// chunked answer.
struct BulkFrame {
    text: String,
    answer: Option<(String, bool)>,
}

impl Lanes {
    fn push(&mut self, out: Out) {
        match out {
            Out::Frame(text) if text.len() <= SMALL_FRAME_BYTES => self.small.push_back(text),
            Out::Frame(text) => self.bulk.push_back(BulkFrame { text, answer: None }),
            Out::Bulk { id, text, last } => self.bulk.push_back(BulkFrame {
                text,
                answer: Some((id, last)),
            }),
            Out::Drop(id) => self.drop_answer(&id),
            Out::Probe => self.probe = true,
            // Kept for last: the frames queued before it still go out.
            Out::Close(code, reason) => self.close = Some((code, reason)),
        }
    }

    /// The next frame to write: small first.
    fn pop(&mut self) -> Option<String> {
        if let Some(text) = self.small.pop_front() {
            return Some(text);
        }
        let frame = self.bulk.pop_front()?;
        match frame.answer {
            Some((id, true)) => {
                self.sent_chunks.remove(&id);
            }
            Some((id, false)) => *self.sent_chunks.entry(id).or_default() += 1,
            None => {}
        }
        Some(frame.text)
    }

    /// The hub cancelled `id` after its exec had finished: the chunks still
    /// queued are not shipped (review w32-1). They would cross a slow uplink
    /// for minutes with nobody waiting, and every later large answer from
    /// this host would wait behind them in this FIFO lane. One small final
    /// `result` takes their place, counting the chunks that did go out, so
    /// the hub's assembly of this id closes cleanly whatever it still holds.
    fn drop_answer(&mut self, id: &str) {
        let before = self.bulk.len();
        self.bulk
            .retain(|f| f.answer.as_ref().is_none_or(|(of, _)| of != id));
        if self.bulk.len() == before {
            return;
        }
        let chunks = self.sent_chunks.remove(id).unwrap_or(0);
        let cut = AgentFrame::Result {
            id: id.to_string(),
            exit_code: -9,
            stdout_b64: String::new(),
            stderr_b64: encode_b64(b"cancelled"),
            truncated: true,
            chunks,
        };
        self.small
            .push_back(encode_agent_frame(&cut).expect("an empty result is small"));
    }
}

/// Whether `gap` of wall clock between two beats says the process was
/// suspended in between: more than two heartbeats, by when the hub has
/// dropped the connection.
fn beat_gap_means_suspended(gap: Duration) -> bool {
    gap > HEARTBEAT * 2
}

async fn write_loop<S>(
    mut sink: SplitSink<WebSocketStream<S>, Message>,
    mut rx: mpsc::UnboundedReceiver<Out>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut lanes = Lanes::default();
    loop {
        // Everything queued meanwhile is sorted before the next write.
        while let Ok(out) = rx.try_recv() {
            lanes.push(out);
        }
        if std::mem::take(&mut lanes.probe) {
            if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                return;
            }
            continue;
        }
        if let Some(text) = lanes.pop() {
            if sink.send(Message::Text(text.into())).await.is_err() {
                return;
            }
            continue;
        }
        if let Some((code, reason)) = lanes.close.take() {
            // A close reason is at most `CLOSE_REASON_MAX` bytes on the
            // wire.
            let mut reason = reason;
            while reason.len() > CLOSE_REASON_MAX {
                reason.pop();
            }
            let frame = CloseFrame {
                code,
                reason: reason.into(),
            };
            let _ = sink.send(Message::Close(Some(frame))).await;
            let _ = sink.close().await;
            return;
        }
        match rx.recv().await {
            Some(out) => lanes.push(out),
            None => break,
        }
    }
    let _ = sink.close().await;
}

/// What one connection knows about its hub beyond the frames themselves.
#[derive(Default)]
struct Link {
    /// The hub's `welcome.proto`: answers are chunked only toward a hub at
    /// [`fleet_proto::CHUNKED_PROTO`].
    hub_proto: u32,
    /// Pieces of chunked uploads, until their final `upload`.
    assembly: fleet_proto::Assembly,
}

/// Act on one hub frame. Nothing here waits: work is spawned, and answers go
/// out through the writer.
fn handle(
    frame: HubFrame,
    agent: &Arc<Agent>,
    out: &mpsc::UnboundedSender<Out>,
    inflight: &InFlight,
    link: &mut Link,
) {
    let hub_proto = link.hub_proto;
    match frame {
        HubFrame::UploadChunk { id, bytes_b64 } => {
            // A chunk that cannot be kept fails its upload: the final frame
            // counts the chunks, and a short count writes nothing.
            let kept = decode_b64(&bytes_b64).and_then(|bytes| {
                link.assembly
                    .push(&id, &bytes, &[], fleet_proto::MAX_PAYLOAD_BYTES)
            });
            if let Err(e) = kept {
                let id = fleet_proto::sanitize_for_log(&id, DUPLICATE_ID_LOG_MAX);
                tracing::warn!(id, error = %e, "[agent] dropping an upload chunk");
            }
        }
        HubFrame::Ping { id } => {
            let pong = encode_agent_frame(&AgentFrame::Pong { id }).expect("a pong is small");
            let _ = out.send(Out::Frame(pong));
        }
        HubFrame::Cancel { id } => {
            // A chunked upload the hub gave up on: its pieces so far are
            // dropped, not kept for a final frame that will not come
            // (review w10-4).
            link.assembly.forget(&id);
            // Under the lock the exec task queues its answer under
            // (`send_result_unless_cancelled`), so either that task sees its
            // entry gone and answers empty, or its chunks are already queued
            // and the `Drop` below finds them.
            let mut running = inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cancel) = running.remove(&id) {
                let _ = cancel.send(());
            }
            // Finished, its answer still queued: not shipped (review w32-1).
            let _ = out.send(Out::Drop(id));
        }
        // Judged, and acted on, at the loop level in `serve` — the ONLY
        // frame that can end the connection, which this function has no way
        // to do. Reaching here at all means the version was already found
        // compatible (or this is an unexpected second `welcome`, which is
        // not a command either way): nothing to do.
        HubFrame::Welcome { .. } => {}
        HubFrame::Exec {
            id,
            argv,
            stdin,
            timeout_ms,
            cap_bytes,
        } => {
            if !agent.first_sight(&id) {
                refuse_duplicate(&id);
                return;
            }
            if *agent.stopping.borrow() {
                let refused = exec::ExecOutcome {
                    exit_code: -9,
                    stdout: Vec::new(),
                    stderr: b"the agent is stopping".to_vec(),
                    truncated: false,
                };
                send_result(out, id, refused, cap_bytes, hub_proto);
                return;
            }
            // Counted before the task is spawned, so a `stop` that races it
            // still waits for this child.
            agent.running.send_modify(|n| *n += 1);
            let running = Running(Arc::clone(agent));
            let (cancel, cancelled) = oneshot::channel();
            inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone(), cancel);
            let request = ExecRequest {
                argv,
                stdin,
                timeout: Duration::from_millis(timeout_ms),
                limits: result_stream_limits(cap_bytes),
                cwd: agent.home.clone(),
            };
            let (agent, out, inflight) = (Arc::clone(agent), out.clone(), Arc::clone(inflight));
            tokio::spawn(async move {
                let _running = running;
                // Resolves on a cancel, when the handle is dropped because
                // the connection went, or when the agent is stopping.
                let stopped = agent.stopped();
                // The hub sent `cancel`: nobody waits for this answer any
                // more, so its output is not shipped (review w10-3: a late
                // multi-MiB answer arriving past the hub's grace cost the
                // whole connection).
                let hub_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = Arc::clone(&hub_cancelled);
                let cancelled = async move {
                    tokio::select! {
                        r = cancelled => {
                            if r.is_ok() {
                                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                        }
                        () = stopped => {}
                    }
                };
                tokio::pin!(cancelled);
                let outcome = tokio::select! {
                    permit = Arc::clone(&agent.slots).acquire_owned() => {
                        let _permit = permit;
                        exec::execute(request, cancelled).await
                    }
                    () = &mut cancelled => exec::ExecOutcome {
                        exit_code: -9,
                        stdout: Vec::new(),
                        stderr: b"cancelled before it started".to_vec(),
                        truncated: false,
                    },
                };
                // The agent is stopping: this child was killed with it, and
                // an answer would read as the command's own failure (exit
                // -9, half its output). Unanswered, the hub sees the
                // connection go and says "may have run" (review w32-2).
                if *agent.stopping.borrow() {
                    inflight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    return;
                }
                let cancelled = exec::ExecOutcome {
                    exit_code: outcome.exit_code,
                    stdout: Vec::new(),
                    stderr: b"cancelled".to_vec(),
                    truncated: true,
                };
                let outcome = if hub_cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                    cancelled.clone()
                } else {
                    outcome
                };
                // Encoded before the lock: a large answer is megabytes of
                // base64, and the read loop takes this lock on every cancel.
                let answer = result_texts(id.clone(), outcome, cap_bytes, hub_proto);
                let mut running = inflight.lock().unwrap_or_else(|e| e.into_inner());
                if running.remove(&id).is_some() {
                    send_texts(&out, &id, answer);
                } else {
                    // A `cancel` took the entry after the child had ended:
                    // nobody waits for this answer either.
                    drop(answer);
                    send_result(&out, id, cancelled, cap_bytes, hub_proto);
                }
            });
        }
        HubFrame::Upload {
            id,
            path,
            mode,
            bytes_b64,
            chunks,
        } => {
            // Taken before the duplicate check, so a replayed id's chunks do
            // not stay behind.
            let before = link.assembly.finish(&id, chunks);
            if !agent.first_sight(&id) {
                refuse_duplicate(&id);
                return;
            }
            let prefix = match before {
                Ok(pieces) => pieces.map(|p| p.first).unwrap_or_default(),
                Err(e) => {
                    let failed = exec::ExecOutcome {
                        exit_code: 1,
                        stdout: Vec::new(),
                        stderr: format!("{path}: {e}; nothing was written").into_bytes(),
                        truncated: false,
                    };
                    send_result(out, id, failed, Some(0), hub_proto);
                    return;
                }
            };
            // Counted like an exec, so a stop waits for a write in flight
            // instead of cutting it mid-file (review w32-3).
            agent.running.send_modify(|n| *n += 1);
            let running = Running(Arc::clone(agent));
            let (agent, out) = (Arc::clone(agent), out.clone());
            tokio::spawn(async move {
                let _running = running;
                let _permit = Arc::clone(&agent.slots).acquire_owned().await;
                let home = agent.home.clone().unwrap_or_default();
                let written = tokio::task::spawn_blocking(move || {
                    let target = exec::resolve_path(&home, &path);
                    let last = decode_b64(&bytes_b64).map_err(|e| format!("{path}: {e}"))?;
                    let mut bytes = prefix;
                    bytes.extend_from_slice(&last);
                    exec::write_upload(&target, mode, &bytes)
                        .map_err(|e| format!("{}: {e}", target.display()))
                })
                .await
                .unwrap_or_else(|e| Err(format!("the upload task failed: {e}")));
                let outcome = match written {
                    Ok(()) => exec::ExecOutcome {
                        exit_code: 0,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        truncated: false,
                    },
                    Err(why) => exec::ExecOutcome {
                        exit_code: 1,
                        stdout: Vec::new(),
                        stderr: why.into_bytes(),
                        truncated: false,
                    },
                };
                // An upload's answer is empty or one error line; the hub
                // judges it against its floor, which a smallest cap fits.
                send_result(&out, id, outcome, Some(0), hub_proto);
            });
        }
    }
}

/// The most of a request `id` [`sanitize_for_log`] keeps when it is logged.
/// Generous next to a real id (a uuid, 36 bytes), bounded because it is
/// peer-controlled text.
///
/// [`sanitize_for_log`]: fleet_proto::sanitize_for_log
const DUPLICATE_ID_LOG_MAX: usize = 64;

/// A replayed id runs nothing and answers nothing. An answer would carry the
/// same id, and the hub would hand it to whichever caller holds that id now.
fn refuse_duplicate(id: &str) {
    let id = fleet_proto::sanitize_for_log(id, DUPLICATE_ID_LOG_MAX);
    tracing::warn!(id, "[agent] refusing a request id already seen");
}

/// Queue a request's answer: in [`fleet_proto::CHUNK_BYTES`] pieces toward a
/// hub that speaks them, so a pong or a probe's answer behind it is not held
/// up by the whole of it (the writer's small lane overtakes the pieces).
fn send_result(
    out: &mpsc::UnboundedSender<Out>,
    id: String,
    outcome: exec::ExecOutcome,
    cap_bytes: Option<u64>,
    hub_proto: u32,
) {
    let texts = result_texts(id.clone(), outcome, cap_bytes, hub_proto);
    send_texts(out, &id, texts);
}

/// Queue the frames [`result_texts`] made for `id`.
fn send_texts(out: &mpsc::UnboundedSender<Out>, id: &str, texts: Vec<String>) {
    let chunked = texts.len() > 1;
    let n = texts.len();
    for (i, text) in texts.into_iter().enumerate() {
        let _ = out.send(if chunked {
            Out::Bulk {
                id: id.to_string(),
                text,
                last: i + 1 == n,
            }
        } else {
            Out::Frame(text)
        });
    }
}

/// The encoded frames of one answer ([`send_result`]): one `result` within
/// the hub's budget, or — toward a proto-2 hub, for an answer over one
/// chunk — its chunks and a final `result`.
fn result_texts(
    id: String,
    outcome: exec::ExecOutcome,
    cap_bytes: Option<u64>,
    hub_proto: u32,
) -> Vec<String> {
    let frames = fleet_proto::result_frames(
        &id,
        outcome.exit_code,
        &outcome.stdout,
        &outcome.stderr,
        outcome.truncated,
        hub_proto,
    );
    if frames.len() == 1 {
        return vec![result_frame(id, outcome, cap_bytes)];
    }
    frames
        .iter()
        .map(|f| encode_agent_frame(f).expect("a chunk is a small frame"))
        .collect()
}

/// Encode a `result` that fits the budget the hub will decode it against.
/// `execute` already truncated to the matching limits, so the fallback only
/// fires for an absurd id.
fn result_frame(id: String, outcome: exec::ExecOutcome, cap_bytes: Option<u64>) -> String {
    let frame = AgentFrame::Result {
        id: id.clone(),
        exit_code: outcome.exit_code,
        stdout_b64: encode_b64(&outcome.stdout),
        stderr_b64: encode_b64(&outcome.stderr),
        truncated: outcome.truncated,
        chunks: 0,
    };
    encode_agent_frame_within(&frame, result_budget(cap_bytes)).unwrap_or_else(|e| {
        let fallback = AgentFrame::Result {
            chunks: 0,
            id,
            exit_code: -1,
            stdout_b64: String::new(),
            stderr_b64: encode_b64(format!("the answer did not fit: {e}").as_bytes()),
            truncated: true,
        };
        encode_agent_frame(&fallback).expect("an empty result fits")
    })
}

/// This machine's name, for `hello`.
fn host_name() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer and its length are this function's own.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let name = String::from_utf8_lossy(&buf[..end]).into_owned();
            if !name.is_empty() {
                return name;
            }
        }
    }
    "unknown".to_string()
}

/// This agent's reconnect curve: [`BACKOFF_BASE`] doubling to
/// [`BACKOFF_CAP`], jittered, from the shared [`fleet_proto::backoff`].
fn backoff() -> Backoff {
    Backoff::new(BACKOFF_BASE, BACKOFF_CAP)
}

/// Reports to systemd what the agent is doing (`sd_notify`'s `STATUS=`), which
/// `status` reads back through `systemctl show`. The agent keeps no state
/// file: this is how "is it connected" is answered.
pub struct Notifier {
    socket: Option<PathBuf>,
    /// Where no systemd reads `STATUS=` (launchd on a Mac): the same line,
    /// written to [`STATUS_FILE`] under `$HOME`, which `fleet-agent status`
    /// reads back.
    file: Option<PathBuf>,
    /// The same line, kept for the in-process updater
    /// ([`crate::self_update`]), which has no `systemctl show` to read it.
    link: Arc<LinkStatus>,
}

/// What the connection loop says about itself, for whoever runs in the same
/// process: the last status line, and a wake-up when the hub refused this
/// agent's protocol (an update is the only way forward).
#[derive(Default)]
pub struct LinkStatus {
    line: std::sync::Mutex<String>,
    pub refused: tokio::sync::Notify,
    /// The agent this process serves with, once `run` has built it: what a
    /// restart in place stops first (review w32-3).
    agent: std::sync::OnceLock<Arc<Agent>>,
}

impl LinkStatus {
    /// The serving agent, if `run` has built it.
    pub fn agent(&self) -> Option<Arc<Agent>> {
        self.agent.get().cloned()
    }

    /// Set once by `run`; a second call is ignored.
    pub fn set_agent(&self, agent: &Arc<Agent>) {
        let _ = self.agent.set(Arc::clone(agent));
    }

    /// Connected, as `fleet-agent status` reads it: the line starts [`CONNECTED`].
    pub fn connected(&self) -> bool {
        self.line().starts_with(CONNECTED)
    }

    pub fn line(&self) -> String {
        self.line.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

impl Notifier {
    /// The socket systemd named in `$NOTIFY_SOCKET`, if any.
    pub fn from_env() -> Self {
        Self::at(std::env::var_os("NOTIFY_SOCKET").map(PathBuf::from))
    }

    pub fn at(socket: Option<PathBuf>) -> Self {
        Self {
            socket,
            file: None,
            link: Arc::default(),
        }
    }

    /// Also write each status line to `path` (best effort).
    pub fn with_file(mut self, path: Option<PathBuf>) -> Self {
        self.file = path;
        self
    }

    pub fn link(&self) -> Arc<LinkStatus> {
        Arc::clone(&self.link)
    }

    /// Best effort: a failed report must never stop the agent.
    pub fn status(&self, text: &str) {
        if let Ok(mut l) = self.link.line.lock() {
            *l = text.to_string();
        }
        #[cfg(unix)]
        if let Some(socket) = &self.socket {
            let _ = send_notify(
                socket,
                format!("STATUS={}\n", text.replace('\n', " ")).as_bytes(),
            );
        }
        #[cfg(not(unix))]
        let _ = text;
        if let Some(path) = &self.file {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, format!("{}\n", text.replace('\n', " ")));
        }
    }
}

/// Where the status line goes when no systemd takes it, relative to `$HOME`
/// (beside [`fleet_proto::identity::RELATIVE_PATH`]).
pub const STATUS_FILE: &str = ".local/state/fleet-agent/status";

#[cfg(unix)]
fn send_notify(socket: &Path, message: &[u8]) -> std::io::Result<()> {
    let sock = std::os::unix::net::UnixDatagram::unbound()?;
    // systemd usually names an abstract socket, spelled with a leading `@`.
    #[cfg(target_os = "linux")]
    if let Some(name) = socket
        .as_os_str()
        .to_str()
        .and_then(|s| s.strip_prefix('@'))
    {
        use std::os::linux::net::SocketAddrExt;
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
        sock.send_to_addr(message, &addr)?;
        return Ok(());
    }
    sock.send_to(message, socket)?;
    Ok(())
}

/// A wall-clock time for a status line, in UTC.
fn utc(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs = unix_secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

fn now_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    utc(secs)
}

/// Said beside a refusal that means the hub no longer takes this host as
/// an agent.
pub const FORGOTTEN_HINT: &str = "the hub does not take this host as an agent any more; if it was \
     removed, remove the agent too: `fleet-agent uninstall` (add --user for a user unit)";

/// Whether `e` says the hub no longer knows this host as an agent: its
/// token is unknown (401), or the host is not an agent host (403).
fn forgotten_by_hub(e: &DialError) -> bool {
    match e {
        DialError::Refused { status: 401, .. } => true,
        DialError::Refused { status: 403, body } => body.contains("not an agent host"),
        _ => false,
    }
}

/// Dial, serve, and dial again, forever. `beats` makes each connection's beat
/// source and `sleep` waits out a backoff delay — both injected so a test can
/// drive reconnection without a clock.
pub async fn run_with<B, F, Fut>(
    dialer: &Dialer,
    agent: &Arc<Agent>,
    notifier: &Notifier,
    mut beats: B,
    mut sleep: F,
) -> std::convert::Infallible
where
    B: FnMut() -> Beats,
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let url = dialer.endpoint().url().to_string();
    let mut backoff = backoff();
    loop {
        notifier.status(&format!("connecting to {url}"));
        let (why, version_refused) = match dialer.dial().await {
            Ok(ws) => {
                tracing::info!(hub = %url, "[agent] connected");
                // "connected" is said at the hub's `welcome`, not here: the
                // line is what `fleet-agent status`, the service state and
                // the self-update's readiness read (review w32-6).
                let served = serve_with(ws, agent, beats(), || {
                    notifier.status(&format!("{CONNECTED} {url} since {}", now_utc()));
                })
                .await;
                let version_refused = matches!(served.end, SessionEnd::VersionRefused(_));
                if matches!(served.end, SessionEnd::Superseded(_)) {
                    // Another agent holds this host's connection. Dialling
                    // back at once would only take it over again: wait the
                    // slowest interval, so the pair settles instead of
                    // trading the connection every second.
                    backoff.force_max();
                } else if served.heard_any && !version_refused {
                    backoff.reset();
                }
                (served.end.to_string(), version_refused)
            }
            // A removed host (or one moved back to SSH) is refused for good:
            // say so where `status` and systemd show it, and how to remove
            // the agent, instead of a bare 401 every minute (review w10-6).
            Err(e) if forgotten_by_hub(&e) => {
                backoff.force_max();
                (format!("{e} ({FORGOTTEN_HINT})"), false)
            }
            Err(e) => (e.to_string(), false),
        };
        if version_refused {
            // Not the normal growing sequence from the start: a version
            // mismatch does not heal by retrying sooner, only by a hub (or
            // agent) upgrade, so jump straight to the slowest interval and
            // stay there — quietly enough not to spam, but still reachable
            // once the fix lands.
            backoff.force_max();
            tracing::error!(hub = %url, "[agent] {why}");
            notifier.link.refused.notify_one();
        }
        let delay = backoff.next(jitter());
        if !version_refused {
            tracing::warn!(hub = %url, "[agent] {why}; dialling again in {:.1}s", delay.as_secs_f64());
        }
        notifier.status(&format!(
            "reconnecting in {}s: {why}",
            delay.as_secs_f64().ceil()
        ));
        sleep(delay).await;
    }
}

/// How long a panicked self-update pass waits before it starts again.
const SELF_UPDATE_RESTART: Duration = Duration::from_secs(60);

/// Run the self-update pass, and start it again whenever it panics. It used
/// to be spawned and forgotten: one panic (a failed stderr write on a full
/// disk) ended it silently, and claude-fleet-htz stayed on dev.327 for three
/// days while the hub offered dev.462. A pass that returns has decided to
/// stop (switched off, nothing to update with), which is left alone.
async fn supervise_self_update(
    u: crate::self_update::SelfUpdate,
    config: crate::config::Config,
    link: Arc<LinkStatus>,
) {
    supervise(
        move || {
            let (u, config, link) = (u.clone(), config.clone(), Arc::clone(&link));
            async move { u.run(&config, link).await }
        },
        SELF_UPDATE_RESTART,
    )
    .await;
}

/// Run what `make` builds, again after `restart` each time it panics.
async fn supervise<F, Fut>(mut make: F, restart: Duration)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    loop {
        match tokio::spawn(make()).await {
            Err(e) if e.is_panic() => {
                tracing::warn!(
                    "[agent] the self-update pass panicked; starting it again in {}s",
                    restart.as_secs()
                );
                tokio::time::sleep(restart).await;
            }
            _ => return,
        }
    }
}

/// `fleet-agent run`: serve `config`'s hub until SIGTERM or SIGINT, then kill
/// whatever is still running and return.
pub async fn run(
    config: crate::config::Config,
    self_update: Option<crate::self_update::SelfUpdate>,
) -> Result<(), String> {
    let notifier = Notifier::from_env();
    // No systemd to keep the line (launchd, or a hand-started agent): a file
    // `fleet-agent status` can read instead.
    let notifier = if std::env::var_os("NOTIFY_SOCKET").is_none() {
        let file = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
            .map(|h| h.join(STATUS_FILE));
        notifier.with_file(file)
    } else {
        notifier
    };
    if let Some(u) = self_update {
        let (config, link) = (config.clone(), notifier.link());
        tokio::spawn(supervise_self_update(u, config, link));
    }
    // Under systemd --user, keeps the tmux servers the hub starts out of this
    // unit's cgroup, so an oom-kill of the agent is not one of every session.
    tokio::spawn(crate::scope::run());
    let endpoint = Endpoint::parse(&config.hub, config.insecure)?;
    let proxy = crate::proxy::Proxy::resolve(config.proxy.as_deref(), endpoint.host(), |k| {
        std::env::var(k).ok()
    })?;
    if let Some(p) = &proxy {
        tracing::info!(proxy = %format!("{}:{}", p.host, p.port), "[agent] reaching the hub through a proxy");
    }
    let dialer =
        Arc::new(Dialer::new(endpoint, config.token, config.ca_file.as_deref())?.with_proxy(proxy));
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute());
    let agent = Agent::with_report_errors(home.clone(), exec::MAX_CONCURRENT, config.report_errors);
    if let Some(home) = home {
        agent.set_identity_home(home, dialer.endpoint().url().to_string());
    }
    notifier.link().set_agent(&agent);
    // Bound before the first dial, so the first `hello` already says where
    // the hooks can post. A port that is taken (a second agent on this
    // machine, another service) is logged and left: the hub then keeps this
    // host's hooks on its public URL, as before the relay existed.
    if config.hook_port != 0 {
        match crate::hook_relay::bind(config.hook_port).await {
            Ok(listener) => {
                agent.set_hook_port(config.hook_port);
                tracing::info!(
                    port = config.hook_port,
                    "[agent] hook relay listening on 127.0.0.1"
                );
                tokio::spawn(crate::hook_relay::serve(listener, Arc::clone(&dialer)));
            }
            Err(e) => tracing::warn!(
                port = config.hook_port,
                error = %e,
                "[agent] hook relay not started; the hub keeps this host's hooks on its public URL"
            ),
        }
    }
    let stop = shutdown_signal()?;
    tokio::select! {
        never = run_with(&dialer, &agent, &notifier, Beats::heartbeat, tokio::time::sleep) => match never {},
        () = stop => {}
    }
    tracing::info!("[agent] stopping: killing what is still running");
    notifier.status("stopping");
    // Bounded well inside systemd's own 90 s stop timeout.
    if tokio::time::timeout(Duration::from_secs(10), agent.stop())
        .await
        .is_err()
    {
        tracing::warn!("[agent] children still running after 10 s; exiting anyway");
    }
    Ok(())
}

/// Resolves on SIGTERM (systemd's stop) or SIGINT (a terminal's Ctrl-C).
/// Installed before serving starts, so a stop that arrives early is not lost.
fn shutdown_signal() -> Result<impl std::future::Future<Output = ()>, String> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term =
            signal(SignalKind::terminate()).map_err(|e| format!("SIGTERM handler: {e}"))?;
        let mut int =
            signal(SignalKind::interrupt()).map_err(|e| format!("SIGINT handler: {e}"))?;
        Ok(async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async {
            let _ = tokio::signal::ctrl_c().await;
        })
    }
}

#[cfg(test)]
mod tests {

    /// A panicked self-update pass starts again; one that returns stays done.
    #[tokio::test]
    async fn a_panicked_self_update_pass_starts_again() {
        let runs = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let r = Arc::clone(&runs);
        super::supervise(
            move || {
                let n = r.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if n < 2 {
                        panic!("failed printing to stderr: No space left on device");
                    }
                }
            },
            Duration::from_millis(1),
        )
        .await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// Review w32-1: a `cancel` that finds its exec finished drops what is
    /// still queued of the answer. One small `result` closes it, counting
    /// the chunks already written; other answers keep their place.
    #[test]
    fn a_cancelled_answers_queued_chunks_are_not_shipped() {
        let big = |c: char| c.to_string().repeat(SMALL_FRAME_BYTES + 1);
        let bulk = |id: &str, text: String, last| Out::Bulk {
            id: id.into(),
            text,
            last,
        };
        let mut lanes = Lanes::default();
        for c in ['a', 'b', 'c'] {
            lanes.push(bulk("gone", big(c), false));
        }
        lanes.push(bulk("gone", "final-gone".into(), true));
        lanes.push(bulk("kept", big('k'), false));
        lanes.push(bulk("kept", "final-kept".into(), true));
        assert_eq!(lanes.pop(), Some(big('a')), "one chunk is on the wire");
        lanes.push(Out::Drop("gone".into()));
        let cut = lanes.pop().expect("the small result that closes it");
        match decode_agent_frame(&cut).expect("an agent frame") {
            AgentFrame::Result {
                id,
                chunks,
                truncated,
                stdout_b64,
                ..
            } => {
                assert_eq!((id.as_str(), chunks, truncated), ("gone", 1, true));
                assert!(stdout_b64.is_empty());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(lanes.pop(), Some(big('k')));
        assert_eq!(lanes.pop().as_deref(), Some("final-kept"));
        assert_eq!(lanes.pop(), None);
        // Nothing queued for the id: a cancel of a running or unknown
        // request adds no frame.
        lanes.push(Out::Drop("gone".into()));
        lanes.push(Out::Drop("never".into()));
        assert_eq!(lanes.pop(), None);
    }

    /// A pong queued behind a big result goes out first; big frames keep
    /// their order; a close waits for what was queued before it.
    #[test]
    fn small_frames_overtake_bulk_ones_and_a_close_goes_last() {
        let mut lanes = Lanes::default();
        let big = |c: char| c.to_string().repeat(SMALL_FRAME_BYTES + 1);
        // Review w14-1: a probe is owed until the writer takes it, and a
        // lid closed for five minutes reads as a suspend.
        lanes.push(Out::Probe);
        assert!(std::mem::take(&mut lanes.probe));
        assert!(beat_gap_means_suspended(Duration::from_secs(300)));
        assert!(!beat_gap_means_suspended(
            HEARTBEAT + Duration::from_secs(5)
        ));
        lanes.push(Out::Frame(big('a')));
        lanes.push(Out::Frame(big('b')));
        lanes.push(Out::Close(CloseCode::Normal, "bye".into()));
        lanes.push(Out::Frame("pong".into()));
        assert_eq!(lanes.pop().as_deref(), Some("pong"));
        assert_eq!(lanes.pop(), Some(big('a')));
        assert_eq!(lanes.pop(), Some(big('b')));
        assert_eq!(lanes.pop(), None);
        assert!(lanes.close.is_some(), "the close is kept for last");

        // A chunked answer's final `result` is small, and still never
        // overtakes its own chunks.
        let mut lanes = Lanes::default();
        let bulk = |text: String, last| Out::Bulk {
            id: "r1".into(),
            text,
            last,
        };
        lanes.push(bulk(big('c'), false));
        lanes.push(bulk("final".into(), true));
        lanes.push(Out::Frame("pong".into()));
        assert_eq!(lanes.pop().as_deref(), Some("pong"));
        assert_eq!(lanes.pop(), Some(big('c')));
        assert_eq!(lanes.pop().as_deref(), Some("final"));
    }

    use super::*;
    use crate::test_util::{alive, wait_for_pid};
    use fleet_proto::{
        decode_agent_frame, decode_b64, encode_b64, encode_hub_frame, result_budget,
        result_stream_limits, AgentFrame, HubFrame,
    };
    use futures_util::{SinkExt, StreamExt};
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::handshake::server::{
        ErrorResponse, Request as HsRequest, Response as HsResponse,
    };
    use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};

    // No test here waits on a clock. Beats are fired by hand, backoff delays
    // are recorded instead of slept, and every real-clock bound below is only
    // how long to wait before calling a test FAILED.

    const PATIENCE: Duration = Duration::from_secs(10);
    const TOKEN: &str = "laptop-host-token";

    fn big_config() -> WebSocketConfig {
        WebSocketConfig::default()
            .max_message_size(Some(fleet_proto::MAX_FRAME_BYTES))
            .max_frame_size(Some(fleet_proto::MAX_FRAME_BYTES))
    }

    /// What the hub side of a test saw of the upgrade request.
    #[derive(Debug, Clone, Default)]
    struct Seen {
        path: String,
        authorization: Option<String>,
    }

    /// A stand-in hub: a real listener speaking real WebSocket, driven by the
    /// test frame by frame.
    struct FakeHub {
        listener: TcpListener,
        addr: SocketAddr,
    }

    type HubSide = WebSocketStream<TcpStream>;

    // The handshake callbacks' `Result` type is tungstenite's, not ours.
    #[allow(clippy::result_large_err)]
    impl FakeHub {
        async fn new() -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            Self { listener, addr }
        }

        fn dialer(&self) -> Dialer {
            let ep = Endpoint::parse(&format!("ws://{}", self.addr), true).unwrap();
            Dialer::new(ep, TOKEN.into(), None).unwrap()
        }

        /// Accept one upgrade, recording what it asked for.
        async fn accept(&self) -> (HubSide, Seen) {
            let (tcp, _) = tokio::time::timeout(PATIENCE, self.listener.accept())
                .await
                .expect("the agent dialled")
                .unwrap();
            let seen = Arc::new(Mutex::new(Seen::default()));
            let record = Arc::clone(&seen);
            let cb = move |req: &HsRequest, resp: HsResponse| {
                let mut s = record.lock().unwrap();
                s.path = req.uri().path().to_string();
                s.authorization = req
                    .headers()
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string());
                Ok(resp)
            };
            let ws = tokio_tungstenite::accept_hdr_async_with_config(tcp, cb, Some(big_config()))
                .await
                .unwrap();
            let seen = seen.lock().unwrap().clone();
            (ws, seen)
        }

        /// Answer one upgrade with an HTTP error instead.
        async fn refuse(&self, status: u16, body: &str) {
            let (tcp, _) = tokio::time::timeout(PATIENCE, self.listener.accept())
                .await
                .expect("the agent dialled")
                .unwrap();
            let body = body.to_string();
            let cb = move |_: &HsRequest, _: HsResponse| -> Result<HsResponse, ErrorResponse> {
                let mut e = ErrorResponse::new(Some(body));
                *e.status_mut() =
                    tokio_tungstenite::tungstenite::http::StatusCode::from_u16(status).unwrap();
                Err(e)
            };
            let _ = tokio_tungstenite::accept_hdr_async(tcp, cb).await;
        }
    }

    /// The next agent frame, or `None` once the agent closed the socket.
    async fn next_frame(ws: &mut HubSide) -> Option<(AgentFrame, usize)> {
        loop {
            match tokio::time::timeout(PATIENCE, ws.next())
                .await
                .expect("a frame in time")
            {
                Some(Ok(Message::Text(t))) => {
                    return Some((decode_agent_frame(&t).expect("an agent frame"), t.len()))
                }
                Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return None,
                Some(Ok(other)) => panic!("unexpected message {other:?}"),
            }
        }
    }

    async fn send(ws: &mut HubSide, frame: &HubFrame) {
        ws.send(Message::Text(encode_hub_frame(frame).unwrap().into()))
            .await
            .unwrap();
    }

    fn exec(id: &str, argv: &[&str], cap: Option<u64>) -> HubFrame {
        HubFrame::Exec {
            id: id.into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            stdin: None,
            timeout_ms: 60_000,
            cap_bytes: cap,
        }
    }

    /// The result for `id`, skipping anything else.
    async fn result_for(ws: &mut HubSide, id: &str) -> (i32, Vec<u8>, Vec<u8>, bool, usize) {
        loop {
            match next_frame(ws).await.expect("the socket is open") {
                (
                    AgentFrame::Result {
                        id: got,
                        exit_code,
                        stdout_b64,
                        stderr_b64,
                        truncated,
                        ..
                    },
                    len,
                ) if got == id => {
                    return (
                        exit_code,
                        decode_b64(&stdout_b64).unwrap(),
                        decode_b64(&stderr_b64).unwrap(),
                        truncated,
                        len,
                    )
                }
                _ => continue,
            }
        }
    }

    /// A connected pair: the hub's side, the agent's `serve` running, and the
    /// hand that fires its beats.
    struct Pair {
        hub: HubSide,
        seen: Seen,
        served: tokio::task::JoinHandle<Served>,
        beats: mpsc::UnboundedSender<oneshot::Sender<bool>>,
    }

    impl Pair {
        /// One beat; whether the connection survived it.
        async fn beat(&self) -> bool {
            let (tx, rx) = oneshot::channel();
            self.beats.send(tx).unwrap();
            tokio::time::timeout(PATIENCE, rx)
                .await
                .unwrap()
                .unwrap_or(false)
        }
    }

    /// A `welcome` naming a compatible, current `PROTO_VERSION` — what a
    /// real hub built from this same crate sends. Every test using [`pair`]/
    /// [`pair_with`] gets one automatically, so it exercises the SAME
    /// must-see-welcome-first gate every real connection does, without every
    /// other test in this file needing to know that gate exists.
    fn compatible_welcome() -> HubFrame {
        HubFrame::Welcome {
            hub_version: "0.9.0".into(),
            proto: fleet_proto::PROTO_VERSION,
            host_alias: None,
        }
    }

    async fn pair_with(agent: Arc<Agent>) -> Pair {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let (beats, rx) = mpsc::unbounded_channel();
        let served = tokio::spawn(async move {
            let ws = dialer.dial().await.expect("the dial");
            serve(ws, &agent, Beats::Manual(rx)).await
        });
        let (mut hub, seen) = fake.accept().await;
        match next_frame(&mut hub).await {
            Some((AgentFrame::Hello { .. }, _)) => {}
            other => panic!("the first frame must be hello, got {other:?}"),
        }
        send(&mut hub, &compatible_welcome()).await;
        // A barrier: the agent's `serve` loop processes one message at a
        // time in order, so a `pong` for THIS ping can only come after the
        // welcome just sent was already acted on (`welcomed = true`) —
        // without this, a test that fires its first beat immediately after
        // `pair_with` returns could race the agent still processing the
        // welcome, and see a beat with no welcome yet as a version refusal.
        send(
            &mut hub,
            &HubFrame::Ping {
                id: "pair-barrier".into(),
            },
        )
        .await;
        match next_frame(&mut hub).await {
            Some((AgentFrame::Pong { id }, _)) if id == "pair-barrier" => {}
            other => panic!("expected the barrier's pong, got {other:?}"),
        }
        Pair {
            hub,
            seen,
            served,
            beats,
        }
    }

    async fn pair() -> Pair {
        pair_with(quiet_agent(None, crate::exec::MAX_CONCURRENT)).await
    }

    /// A test agent with the heartbeat report flush OFF.
    ///
    /// `crate::report::ring()` is process-global and this binary's tests run
    /// in parallel, so any pair that flushed would race every other one for
    /// the same queue and swallow reports meant for another test's hub. The
    /// tests about the error channel itself opt in with [`reporting_pair`],
    /// serialised on [`REPORT_LOCK`]; everything else stays quiet.
    fn quiet_agent(home: Option<PathBuf>, concurrency: usize) -> Arc<Agent> {
        Agent::with_report_errors(home, concurrency, false)
    }

    /// Held for the whole of a test that drives the report ring — see
    /// [`quiet_agent`]. The ring's own tests take it too.
    use crate::report::TEST_RING_LOCK as REPORT_LOCK;

    /// A pair whose agent DOES flush reports. Take [`REPORT_LOCK`] first,
    /// and empty the ring of whatever earlier tests left in it.
    async fn reporting_pair() -> Pair {
        pair_with(Agent::with_report_errors(
            None,
            crate::exec::MAX_CONCURRENT,
            true,
        ))
        .await
    }

    /// [`pair_with`], but the fake hub never sends `welcome` — what a hub
    /// built before this protocol version exists does. Only for the tests
    /// about that gate itself; everything else should use [`pair`].
    async fn pair_before_welcome(agent: Arc<Agent>) -> Pair {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let (beats, rx) = mpsc::unbounded_channel();
        let served = tokio::spawn(async move {
            let ws = dialer.dial().await.expect("the dial");
            serve(ws, &agent, Beats::Manual(rx)).await
        });
        let (mut hub, seen) = fake.accept().await;
        match next_frame(&mut hub).await {
            Some((AgentFrame::Hello { .. }, _)) => {}
            other => panic!("the first frame must be hello, got {other:?}"),
        }
        Pair {
            hub,
            seen,
            served,
            beats,
        }
    }

    // ── the endpoint ───────────────────────────────────────────────────────

    #[test]
    fn a_hub_url_becomes_its_agent_websocket_url() {
        let cases = [
            ("https://hub.example", "wss://hub.example/agent", 443),
            ("https://hub.example/", "wss://hub.example/agent", 443),
            (
                "https://hub.example:8443",
                "wss://hub.example:8443/agent",
                8443,
            ),
            ("wss://hub.example/agent", "wss://hub.example/agent", 443),
            (
                "https://example.com/fleet",
                "wss://example.com/fleet/agent",
                443,
            ),
        ];
        for (hub, want, port) in cases {
            let ep = Endpoint::parse(hub, false).unwrap_or_else(|e| panic!("{hub}: {e}"));
            assert_eq!(ep.url(), want, "{hub}");
            assert_eq!(ep.port(), port, "{hub}");
            assert!(ep.is_tls());
        }
    }

    /// **A default port the operator wrote stays written.** A hub matches
    /// `allowed_hosts` as an exact string that relaxes only one way: an entry
    /// spelled `hub.example` accepts `Host: hub.example` and
    /// `Host: hub.example:443`, but an entry spelled `hub.example:443` — what
    /// `--public-url https://hub.example:443` puts there — accepts only the
    /// second. `into_client_request` derives `Host` from this URL, so an
    /// agent that started eliding the port would be 403'd by a hub it reached
    /// the day before.
    #[test]
    fn an_explicit_default_port_survives_into_the_websocket_url() {
        let cases = [
            (
                "https://hub.example:443",
                "wss://hub.example:443/agent",
                false,
            ),
            (
                "wss://hub.example:443/agent",
                "wss://hub.example:443/agent",
                false,
            ),
            ("http://127.0.0.1:80", "ws://127.0.0.1:80/agent", true),
            ("ws://localhost:80", "ws://localhost:80/agent", true),
            // …and one that is not written stays unwritten.
            ("https://hub.example", "wss://hub.example/agent", false),
            (
                "https://hub.example:8443",
                "wss://hub.example:8443/agent",
                false,
            ),
        ];
        for (hub, want, insecure) in cases {
            let ep = Endpoint::parse(hub, insecure).unwrap_or_else(|e| panic!("{hub}: {e}"));
            assert_eq!(ep.url(), want, "{hub}");
        }
    }

    /// The design's rule: a plain hub is refused unless the operator says
    /// `--insecure`, which the docs reserve for a loopback test.
    #[test]
    fn a_plain_hub_is_refused_without_insecure() {
        for hub in ["ws://hub.example", "http://hub.example"] {
            let err = Endpoint::parse(hub, false).unwrap_err();
            assert!(err.contains("--insecure"), "{hub}: {err}");
        }
        let ep = Endpoint::parse("http://127.0.0.1:7777", true).unwrap();
        assert_eq!(ep.url(), "ws://127.0.0.1:7777/agent");
        assert_eq!(ep.port(), 7777);
        assert!(!ep.is_tls());
    }

    /// `--insecure` is for a loopback test, as the design reserves it: a
    /// plain hub anywhere else would carry the token across a network.
    #[test]
    fn insecure_is_confined_to_loopback() {
        for ok in [
            "http://127.0.0.1:7777",
            "ws://localhost",
            "http://[::1]:9",
            "ws://127.8.9.10",
        ] {
            assert!(Endpoint::parse(ok, true).is_ok(), "{ok}");
        }
        for far in [
            "http://10.0.0.5",
            "ws://hub.example",
            "http://[fe80::1]:9",
            "http://127.0.0.1.example",
        ] {
            let err = Endpoint::parse(far, true).unwrap_err();
            assert!(err.contains("loopback"), "{far}: {err}");
        }
    }

    #[test]
    fn a_url_that_is_not_a_hub_is_refused() {
        for hub in [
            "",
            "hub.example",
            "ftp://hub.example",
            "https://",
            "https://hub.example?x=1",
        ] {
            assert!(Endpoint::parse(hub, true).is_err(), "{hub:?}");
        }
    }

    // ── the dial ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn the_dial_carries_the_token_to_slash_agent() {
        let p = pair().await;
        assert_eq!(p.seen.path, "/agent");
        assert_eq!(
            p.seen.authorization.as_deref(),
            Some("Bearer laptop-host-token")
        );
    }

    #[tokio::test]
    async fn a_refused_dial_reports_the_status_and_the_hub_s_reason() {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let dial = tokio::spawn(async move { dialer.dial().await });
        fake.refuse(403, "this host's token is readonly").await;
        match dial.await.unwrap() {
            Err(DialError::Refused { status, body }) => {
                assert_eq!(status, 403);
                assert_eq!(body, "this host's token is readonly");
            }
            other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
        }
    }

    /// Review w10-6: a refusal that means the host was removed is told
    /// apart from one that may heal.
    #[test]
    fn a_removed_host_s_refusal_is_recognised() {
        let refused = |status, body: &str| DialError::Refused {
            status,
            body: body.into(),
        };
        assert!(forgotten_by_hub(&refused(401, "")));
        assert!(forgotten_by_hub(&refused(
            403,
            "this host is not an agent host: set its transport to agent"
        )));
        assert!(!forgotten_by_hub(&refused(
            403,
            "this host's token is readonly"
        )));
        assert!(!forgotten_by_hub(&refused(502, "")));
        assert!(!forgotten_by_hub(&DialError::Failed("dns".into())));
    }

    #[tokio::test]
    async fn a_refused_dial_neutralises_and_bounds_the_hub_s_body() {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let dial = tokio::spawn(async move { dialer.dial().await });
        let hostile = format!(
            "bad\r\nfleet-agent[1]: connected\x1b[31m{}",
            "x".repeat(4000)
        );
        fake.refuse(401, &hostile).await;
        match dial.await.unwrap() {
            Err(DialError::Refused { status, body }) => {
                assert_eq!(status, 401);
                assert!(body.len() <= REFUSAL_BODY_LOG_MAX, "{}", body.len());
                assert!(!body.chars().any(char::is_control), "{body:?}");
                assert!(body.starts_with("bad"));
            }
            other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
        }
    }

    #[tokio::test]
    async fn the_hello_names_this_agent() {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let agent = quiet_agent(None, 1);
        let (_beats, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let ws = dialer.dial().await.unwrap();
            serve(ws, &agent, Beats::Manual(rx)).await
        });
        let (mut hub, _) = fake.accept().await;
        match next_frame(&mut hub).await {
            Some((
                AgentFrame::Hello {
                    agent_version,
                    host_name,
                    os,
                    proto,
                    hook_port,
                    instance,
                },
                _,
            )) => {
                assert_eq!(instance.as_deref(), Some(instance_id()));
                assert_eq!(hook_port, None, "no relay bound in this test");
                assert_eq!(agent_version, env!("CARGO_PKG_VERSION"));
                assert!(!host_name.is_empty());
                assert_eq!(os, std::env::consts::OS);
                assert_eq!(proto, fleet_proto::PROTO_VERSION);
            }
            other => panic!("expected hello, got {other:?}"),
        }
    }

    // ── serving ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn an_exec_runs_and_its_result_comes_back() {
        let mut p = pair().await;
        send(&mut p.hub, &exec("e1", &["bash", "-c", "echo hello"], None)).await;
        let (code, out, err, truncated, _) = result_for(&mut p.hub, "e1").await;
        assert_eq!(
            (code, out.as_slice(), err.as_slice(), truncated),
            (0, &b"hello\n"[..], &b""[..], false)
        );
    }

    /// The answer honours the cap the request carried, and fits the budget
    /// the hub decodes it against — both streams full is the worst case.
    #[tokio::test]
    async fn a_capped_answer_is_truncated_and_fits_the_hub_s_budget() {
        let mut p = pair().await;
        let cap = 100;
        send(
            &mut p.hub,
            &exec(
                "e2",
                &[
                    "bash",
                    "-c",
                    "head -c 5000 /dev/zero; head -c 5000 /dev/zero >&2",
                ],
                Some(cap),
            ),
        )
        .await;
        let (code, out, err, truncated, len) = result_for(&mut p.hub, "e2").await;
        assert_eq!(code, 0);
        assert_eq!(out.len(), cap as usize);
        assert_eq!(err.len(), cap as usize);
        assert!(truncated);
        assert!(
            len <= result_budget(Some(cap)),
            "{len} > {}",
            result_budget(Some(cap))
        );
        assert_eq!(result_stream_limits(Some(cap)).per_stream, cap as usize);
    }

    #[tokio::test]
    async fn a_ping_is_answered_with_a_pong_carrying_its_id() {
        let mut p = pair().await;
        send(&mut p.hub, &HubFrame::Ping { id: "p1".into() }).await;
        assert_eq!(
            next_frame(&mut p.hub).await.map(|f| f.0),
            Some(AgentFrame::Pong { id: "p1".into() })
        );
    }

    /// An error queued before the handshake is flushed on the first beat
    /// after `welcome` — the case the channel exists for.
    #[tokio::test]
    async fn queued_reports_are_flushed_on_a_beat_once_welcomed() {
        let _lock = REPORT_LOCK.lock().await;
        crate::report::ring().drain(usize::MAX);
        crate::report::ring().push(fleet_proto::report::Report::error(
            "fleet_agent::conn",
            "earlier dial refused",
        ));
        let mut p = reporting_pair().await;
        assert!(p.beat().await);
        // Skip anything that is not our report, bounded so a genuine
        // regression still fails the test.
        let mut reports = None;
        for _ in 0..5 {
            match next_frame(&mut p.hub).await.map(|f| f.0) {
                Some(AgentFrame::Report { reports: r, .. }) => {
                    reports = Some(r);
                    break;
                }
                _ => continue,
            }
        }
        let reports =
            reports.unwrap_or_else(|| panic!("no report frame within 5 frames after the beat"));
        assert!(reports.iter().any(|r| r.message == "earlier dial refused"));
    }

    /// A full ring of reports at the caps does not fit one frame the hub
    /// would accept, so the flush batches by BYTES: every frame stays under
    /// `REPORT_FRAME_BYTES` (the hub's idle inbound allowance is 64 KiB, and
    /// an oversize frame there closes the connection, it is not truncated),
    /// and what one beat sheds goes out on the next — all of them, once
    /// each, in order.
    #[tokio::test]
    async fn report_frames_stay_under_the_frame_cap_and_carry_the_rest_over() {
        use fleet_proto::report::{Report, FRAME_BATCH_MAX, MESSAGE_MAX, REPORT_FRAME_BYTES};

        let _lock = REPORT_LOCK.lock().await;
        crate::report::ring().drain(usize::MAX);
        // Each one sits just under the clamp, in a 3-byte alphabet: sixteen
        // of them are several times the hub's allowance.
        for i in 0..FRAME_BATCH_MAX {
            let tail = "\u{20ac}".repeat(MESSAGE_MAX - 9);
            let mut r = Report::error("fleet_agent::conn", &format!("carry-{i:02} {tail}"));
            r.context = Some(serde_json::json!({ "stack": "s".repeat(4_000 - 14) }));
            r.clamp();
            assert!(!r.truncated, "the fixture must sit under the caps");
            crate::report::ring().push(r);
        }

        let mut p = reporting_pair().await;
        let mut seen: Vec<String> = Vec::new();
        // Bounded: sixteen reports cannot need more beats than this, and a
        // regression that stopped carrying them over must still fail.
        for round in 0..FRAME_BATCH_MAX {
            if seen.len() == FRAME_BATCH_MAX {
                break;
            }
            // The agent gives up on a hub after `SILENT_BEATS` beats with
            // nothing heard, and answering the ping is also the barrier that
            // puts the beat AFTER it in the agent's single-threaded loop.
            let id = format!("keepalive-{round}");
            send(&mut p.hub, &HubFrame::Ping { id: id.clone() }).await;
            loop {
                match next_frame(&mut p.hub).await {
                    Some((AgentFrame::Pong { id: got }, _)) if got == id => break,
                    Some(_) => continue,
                    None => panic!("the agent closed the socket"),
                }
            }
            assert!(p.beat().await);
            match next_frame(&mut p.hub).await {
                Some((AgentFrame::Report { reports, .. }, len)) => {
                    assert!(
                        len <= REPORT_FRAME_BYTES,
                        "a report frame of {len} bytes would be refused by the hub"
                    );
                    assert!(!reports.is_empty(), "an empty report frame is not sent");
                    seen.extend(reports.iter().map(|r| r.message[..8].to_string()));
                }
                other => panic!("expected a report frame, got {other:?}"),
            }
        }
        let want: Vec<String> = (0..FRAME_BATCH_MAX)
            .map(|i| format!("carry-{i:02}"))
            .collect();
        assert_eq!(seen, want, "every report exactly once, in order");
    }

    /// A replayed id runs nothing and answers nothing: the first run's answer
    /// is the only one, and answering the replay under the same id could hand
    /// it to the wrong caller.
    #[tokio::test]
    async fn a_duplicate_request_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs");
        let script = format!("echo ran >> {}", log.display());
        // One slot, on this single-threaded runtime: requests run in the
        // order they arrived, so "later" finishing proves the replay was
        // either run before it or refused.
        let mut p = pair_with(quiet_agent(None, 1)).await;
        send(&mut p.hub, &exec("dup", &["bash", "-c", &script], None)).await;
        result_for(&mut p.hub, "dup").await;
        send(&mut p.hub, &exec("dup", &["bash", "-c", &script], None)).await;
        send(&mut p.hub, &exec("later", &["true"], None)).await;
        // Nothing but "later"'s answer may arrive.
        match next_frame(&mut p.hub).await {
            Some((AgentFrame::Result { id, .. }, _)) => assert_eq!(id, "later"),
            other => panic!("expected later's result, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "ran\n",
            "the replay ran"
        );
    }

    #[tokio::test]
    async fn cancel_kills_an_in_flight_exec_and_it_still_answers() {
        let mut p = pair().await;
        send(&mut p.hub, &exec("slow", &["sleep", "1000"], None)).await;
        send(&mut p.hub, &HubFrame::Cancel { id: "slow".into() }).await;
        let (code, ..) = result_for(&mut p.hub, "slow").await;
        assert_eq!(code, -9);
    }

    #[tokio::test]
    async fn an_upload_writes_the_file_with_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/token");
        let mut p = pair().await;
        send(
            &mut p.hub,
            &HubFrame::Upload {
                chunks: 0,
                id: "u1".into(),
                path: path.to_str().unwrap().into(),
                mode: 0o600,
                bytes_b64: encode_b64(b"secret"),
            },
        )
        .await;
        let (code, ..) = result_for(&mut p.hub, "u1").await;
        assert_eq!(code, 0);
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// The hub writes a whole message as ONE frame, and a transcript is far
    /// past tungstenite's 16 MiB default frame limit; the agent's socket must
    /// admit it.
    #[tokio::test]
    async fn an_upload_over_tungstenite_s_default_frame_size_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let body = vec![b'x'; 17 * 1024 * 1024];
        let mut p = pair().await;
        send(
            &mut p.hub,
            &HubFrame::Upload {
                chunks: 0,
                id: "big".into(),
                path: path.to_str().unwrap().into(),
                mode: 0o600,
                bytes_b64: encode_b64(&body),
            },
        )
        .await;
        let (code, _, err, ..) = result_for(&mut p.hub, "big").await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), body.len() as u64);
    }

    /// A replayed upload writes nothing either.
    #[tokio::test]
    async fn a_duplicate_upload_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let upload = |body: &[u8]| HubFrame::Upload {
            chunks: 0,
            id: "up".into(),
            path: path.to_str().unwrap().into(),
            mode: 0o600,
            bytes_b64: encode_b64(body),
        };
        // One slot on this single-threaded runtime: see the exec twin above.
        let mut p = pair_with(quiet_agent(None, 1)).await;
        send(&mut p.hub, &upload(b"first")).await;
        result_for(&mut p.hub, "up").await;
        send(&mut p.hub, &upload(b"replayed")).await;
        send(&mut p.hub, &exec("later", &["true"], None)).await;
        match next_frame(&mut p.hub).await {
            Some((AgentFrame::Result { id, .. }, _)) => assert_eq!(id, "later"),
            other => panic!("expected later's result, got {other:?}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
    }

    #[tokio::test]
    async fn a_failed_upload_answers_nonzero_with_the_reason() {
        let mut p = pair().await;
        send(
            &mut p.hub,
            &HubFrame::Upload {
                chunks: 0,
                id: "u2".into(),
                path: "/proc/fleet-agent-cannot-write-here/x".into(),
                mode: 0o644,
                bytes_b64: encode_b64(b"x"),
            },
        )
        .await;
        let (code, _, err, ..) = result_for(&mut p.hub, "u2").await;
        assert_ne!(code, 0);
        assert!(!err.is_empty());
    }

    /// Once past the handshake, a `kind` this build does not know is
    /// skipped, not fatal — the connection stays open, and the NEXT, real
    /// frame is still answered.
    #[tokio::test]
    async fn an_unknown_kind_is_skipped_not_fatal() {
        let mut p = pair().await;
        p.hub
            .send(Message::Text(r#"{"kind":"launch_missiles"}"#.into()))
            .await
            .unwrap();
        send(
            &mut p.hub,
            &HubFrame::Ping {
                id: "still-alive".into(),
            },
        )
        .await;
        match next_frame(&mut p.hub).await {
            Some((AgentFrame::Pong { id }, _)) => assert_eq!(id, "still-alive"),
            other => panic!("expected a pong after the unknown frame, got {other:?}"),
        }
    }

    /// A `kind` the agent DOES know, but whose body will not parse, is
    /// corruption, not evolution: it still closes the connection.
    #[tokio::test]
    async fn a_known_kind_that_will_not_parse_still_closes_the_connection() {
        let mut p = pair().await;
        p.hub
            .send(Message::Text(r#"{"kind":"exec","id":"1"}"#.into()))
            .await
            .unwrap();
        assert!(
            next_frame(&mut p.hub).await.is_none(),
            "the agent closed it"
        );
        let served = tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(served.end, SessionEnd::Protocol(_)), "{served:?}");
    }

    // ── liveness ───────────────────────────────────────────────────────────

    /// Review w50-6: a beat that comes three heartbeats of wall clock after
    /// the last one ends the connection as `Suspended`, closed with Policy,
    /// even though the hub was heard just before it.
    #[tokio::test]
    async fn a_beat_after_a_wall_clock_gap_ends_the_connection_as_suspended() {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let (beats, rx) = mpsc::unbounded_channel();
        let agent = quiet_agent(None, crate::exec::MAX_CONCURRENT);
        let served = tokio::spawn(async move {
            let ws = dialer.dial().await.expect("the dial");
            serve(ws, &agent, Beats::ManualAt(rx)).await
        });
        let (mut hub, _seen) = fake.accept().await;
        match next_frame(&mut hub).await {
            Some((AgentFrame::Hello { .. }, _)) => {}
            other => panic!("the first frame must be hello, got {other:?}"),
        }
        send(&mut hub, &compatible_welcome()).await;
        send(
            &mut hub,
            &HubFrame::Ping {
                id: "barrier".into(),
            },
        )
        .await;
        match next_frame(&mut hub).await {
            Some((AgentFrame::Pong { id }, _)) if id == "barrier" => {}
            other => panic!("expected the barrier's pong, got {other:?}"),
        }
        let beat = |at: std::time::SystemTime| {
            let (tx, rx) = oneshot::channel();
            beats.send((at, tx)).unwrap();
            rx
        };
        let now = std::time::SystemTime::now();
        // One beat on time: the hub was heard, the connection stays.
        let alive = tokio::time::timeout(PATIENCE, beat(now + HEARTBEAT))
            .await
            .unwrap()
            .unwrap_or(false);
        assert!(alive);
        // The next one, three heartbeats of wall clock later.
        let alive = tokio::time::timeout(PATIENCE, beat(now + HEARTBEAT * 4))
            .await
            .unwrap()
            .unwrap_or(false);
        assert!(!alive, "a suspended machine's connection goes");
        let served = tokio::time::timeout(PATIENCE, served)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(served.end, SessionEnd::Suspended);
    }

    #[tokio::test]
    async fn a_silent_hub_is_given_up_on_after_three_beats() {
        let mut p = pair().await;
        // `pair`'s own setup already exchanged a ping/pong (its welcome
        // barrier), which counts as life the same as any other frame does —
        // one beat's worth of "heard" is still outstanding from it. Spend
        // that beat explicitly, so the THREE that follow are unambiguously
        // silent, the same count the connection has always needed.
        assert!(p.beat().await, "still riding the barrier's own life signal");
        assert!(p.beat().await, "one silent beat");
        assert!(p.beat().await, "two silent beats");
        assert!(!p.beat().await, "three: the connection goes");
        assert!(
            next_frame(&mut p.hub).await.is_none(),
            "and the socket closes"
        );
        let served = tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(served.end, SessionEnd::HubSilent);
        // Unlike before this task, `heard_any` can no longer be false for a
        // connection that reached `pair()` at all: a compliant hub always
        // welcomes it first, and that alone is something heard.
        assert!(served.heard_any);
    }

    /// Review w14-1 / w23-3: a silent beat writes a ping to the hub, so a
    /// connection whose far end is gone errs at once instead of after
    /// three beats.
    #[tokio::test]
    async fn a_silent_beat_pings_the_hub() {
        let mut p = pair().await;
        assert!(p.beat().await, "still riding the barrier's own life signal");
        assert!(p.beat().await, "one silent beat");
        let pinged = tokio::time::timeout(PATIENCE, async {
            loop {
                match p.hub.next().await {
                    Some(Ok(Message::Ping(_))) => return true,
                    Some(Ok(_)) => continue,
                    _ => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(pinged, "the agent pinged the hub after a silent beat");
    }

    #[tokio::test]
    async fn any_frame_from_the_hub_resets_the_count() {
        let mut p = pair().await;
        assert!(p.beat().await);
        assert!(p.beat().await);
        send(&mut p.hub, &HubFrame::Ping { id: "alive".into() }).await;
        next_frame(&mut p.hub).await.expect("the pong");
        assert!(
            p.beat().await,
            "heard since the last beat: the count restarts"
        );
        assert!(p.beat().await, "one silent");
        assert!(p.beat().await, "two silent");
        assert!(!p.beat().await, "three silent");
        let served = tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap();
        assert!(served.heard_any);
    }

    /// Children of a connection that went are killed: their answers could
    /// only reach a connection that never asked.
    #[tokio::test]
    async fn a_lost_connection_kills_its_in_flight_children() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("echo $$ > {}; exec sleep 1000", pidfile.display());
        let mut p = pair().await;
        send(&mut p.hub, &exec("orphan", &["bash", "-c", &script], None)).await;
        let pid = wait_for_pid(&pidfile).await;
        p.hub.close(None).await.unwrap();
        drop(p.hub);
        tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap();
        let deadline = std::time::Instant::now() + PATIENCE;
        while alive(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "{pid} outlived its connection"
            );
            tokio::task::yield_now().await;
        }
    }

    /// Stopping the agent — systemd's SIGTERM on `stop` or `restart` — kills
    /// what it is running. The unit's `KillMode=process` leaves children
    /// alone (so tmux servers, which `setsid` themselves, survive), so
    /// nothing else would: a hung child would run, and bill, for ever.
    #[tokio::test]
    async fn stopping_the_agent_kills_its_running_children() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("echo $$ > {}; exec sleep 1000", pidfile.display());
        let agent = quiet_agent(None, 4);
        let mut p = pair_with(Arc::clone(&agent)).await;
        send(&mut p.hub, &exec("hung", &["bash", "-c", &script], None)).await;
        let pid = wait_for_pid(&pidfile).await;

        tokio::time::timeout(PATIENCE, agent.stop())
            .await
            .expect("stop returns once its children are gone");
        assert!(!alive(pid), "{pid} outlived the agent's stop");

        // And nothing new starts once it is stopping: refused before a child
        // is spawned, saying why — not spawned and killed at once, which
        // would let a command start to act.
        send(&mut p.hub, &exec("late", &["true"], None)).await;
        // Review w32-2: the child the stop killed answers nothing. A
        // `result` (exit -9, half its output) would read as the command's
        // own failure; unanswered, the hub sees the connection go. The
        // refusal is therefore the first result on the wire.
        let first = loop {
            match next_frame(&mut p.hub).await.expect("the socket is open") {
                (AgentFrame::Result { id, .. }, _) => break id,
                _ => continue,
            }
        };
        assert_eq!(first, "late", "the killed exec answered");

        // A stop whose restart failed is taken back (w32-3): the agent
        // serves again, and `stop_blocking` is the same stop for a caller
        // that cannot await.
        agent.resume();
        send(&mut p.hub, &exec("again", &["true"], None)).await;
        let (code, ..) = result_for(&mut p.hub, "again").await;
        assert_eq!(code, 0);
        assert!(agent.stop_blocking(Duration::from_secs(5)));
        send(&mut p.hub, &exec("later", &["true"], None)).await;
        let (code, _, err, ..) = result_for(&mut p.hub, "later").await;
        assert_eq!(code, -9);
        assert_eq!(String::from_utf8_lossy(&err), "the agent is stopping");
    }

    // ── reconnecting ───────────────────────────────────────────────────────

    /// The curve itself is [`fleet_proto::backoff`]'s and tested there; what
    /// this pins is that the AGENT still dials on 1 s doubling to 60 s.
    #[test]
    fn the_backoff_doubles_to_its_cap_and_stays_in_the_upper_half_of_each_step() {
        let mut b = backoff();
        let mut step = BACKOFF_BASE;
        for _ in 0..12 {
            // A clone at the same attempt gives the high end of the step.
            let high = b.clone().next(0.999_999);
            let low = b.next(0.0);
            assert_eq!(low, step / 2, "the floor of the step");
            assert!(high <= step && high > step * 9 / 10, "{high:?} vs {step:?}");
            step = (step * 2).min(BACKOFF_CAP);
        }
        assert_eq!(step, BACKOFF_CAP);
        b.reset();
        assert_eq!(b.next(0.0), BACKOFF_BASE / 2);
    }

    /// Review w32-6: the status line says "connected" at the hub's
    /// `welcome`, not at the upgrade. A hub that upgrades and never welcomes
    /// leaves it at "connecting", so `fleet-agent status` and the
    /// self-update's readiness do not read a registration that never was.
    #[tokio::test]
    async fn the_status_says_connected_only_once_the_hub_welcomed() {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let agent = quiet_agent(None, 1);
        let notifier = Notifier::at(None);
        let link = notifier.link();
        let run = tokio::spawn(async move {
            run_with(
                &dialer,
                &agent,
                &notifier,
                || {
                    let (_tx, rx) = mpsc::unbounded_channel();
                    std::mem::forget(_tx);
                    Beats::Manual(rx)
                },
                |_| std::future::pending::<()>(),
            )
            .await
        });
        let (mut ws, _) = fake.accept().await;
        assert!(matches!(
            next_frame(&mut ws).await,
            Some((AgentFrame::Hello { .. }, _))
        ));
        assert!(!link.connected(), "upgraded, not welcomed: {}", link.line());
        assert!(link.line().starts_with("connecting to"), "{}", link.line());
        send(&mut ws, &compatible_welcome()).await;
        send(&mut ws, &HubFrame::Ping { id: "x".into() }).await;
        next_frame(&mut ws).await.expect("pong");
        assert!(link.connected(), "{}", link.line());
        run.abort();
    }

    /// A lost connection is dialled again, after a recorded (not slept)
    /// backoff; refusals push the delay up, and a connection the hub
    /// accepted starts it over.
    #[tokio::test]
    async fn a_lost_connection_is_dialled_again_with_a_growing_backoff() {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let agent = quiet_agent(None, 1);
        let delays = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let record = Arc::clone(&delays);
        let (beat_keep, _) = mpsc::unbounded_channel::<oneshot::Sender<bool>>();
        let run = tokio::spawn(async move {
            let notifier = Notifier::at(None);
            run_with(
                &dialer,
                &agent,
                &notifier,
                || {
                    // Never fed: the connection only ends when the hub ends it.
                    let (_tx, rx) = mpsc::unbounded_channel();
                    std::mem::forget(_tx);
                    Beats::Manual(rx)
                },
                move |d| {
                    record.lock().unwrap().push(d);
                    std::future::ready(())
                },
            )
            .await
        });

        // Refused once (a passing 503; a 401 means the hub forgot this host
        // and jumps straight to the longest wait): the backoff starts to grow.
        fake.refuse(503, "starting up").await;
        // Accepted, heard from (a ping), then dropped by the hub: that
        // connection was a success, so the backoff starts over.
        let (mut ws, _) = fake.accept().await;
        assert!(matches!(
            next_frame(&mut ws).await,
            Some((AgentFrame::Hello { .. }, _))
        ));
        send(&mut ws, &compatible_welcome()).await;
        send(&mut ws, &HubFrame::Ping { id: "x".into() }).await;
        next_frame(&mut ws).await.expect("pong");
        drop(ws);
        // Refused twice: it grows again, from the bottom.
        fake.refuse(503, "starting up").await;
        fake.refuse(503, "starting up").await;
        // And accepted again.
        let (mut ws, _) = fake.accept().await;
        assert!(
            matches!(
                next_frame(&mut ws).await,
                Some((AgentFrame::Hello { .. }, _))
            ),
            "a hello on the new connection"
        );
        run.abort();
        drop(beat_keep);

        let d = delays.lock().unwrap().clone();
        assert_eq!(d.len(), 4, "{d:?}");
        assert!(d[0] <= BACKOFF_BASE, "the first step: {d:?}");
        assert!(
            d[1] <= BACKOFF_BASE,
            "after a connection the hub accepted, the first step again: {d:?}"
        );
        assert!(d[2] >= BACKOFF_BASE && d[2] <= BACKOFF_BASE * 2, "{d:?}");
        assert!(
            d[3] >= BACKOFF_BASE * 2 && d[3] <= BACKOFF_BASE * 4,
            "{d:?}"
        );
    }

    #[test]
    fn force_max_jumps_straight_to_the_cap_and_stays_there() {
        let mut b = backoff();
        b.force_max();
        // Same shape as `the_backoff_doubles_to_its_cap...` above: `next`
        // always returns a point in the upper half of the CURRENT step, so
        // jitter 0.0 is the step's floor and ~1.0 is its ceiling.
        let high = b.clone().next(0.999_999);
        let low = b.next(0.0);
        assert_eq!(
            low,
            BACKOFF_CAP / 2,
            "the step is already the cap's: {low:?}"
        );
        assert!(
            high <= BACKOFF_CAP && high > BACKOFF_CAP * 9 / 10,
            "{high:?}"
        );
        // And the step stays at the cap on the NEXT call too, with no reset.
        assert_eq!(b.next(0.0), BACKOFF_CAP / 2);
    }

    /// A hub whose `welcome.proto` this agent's window refuses: the agent
    /// closes the connection ITSELF, with the version-refused code and a
    /// reason naming which side to update — never the normal
    /// `SessionEnd::Closed`.
    #[tokio::test]
    async fn an_incompatible_hub_is_refused_by_the_agent_with_the_version_code() {
        let mut p = pair_before_welcome(quiet_agent(None, crate::exec::MAX_CONCURRENT)).await;
        p.hub
            .send(Message::Text(
                encode_hub_frame(&HubFrame::Welcome {
                    hub_version: "0.1.0".into(),
                    proto: 0,
                    host_alias: None,
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        match tokio::time::timeout(PATIENCE, p.hub.next())
            .await
            .expect("a close in time")
        {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), VERSION_REFUSED_CLOSE_CODE);
                let reason = frame.reason.to_string();
                assert!(reason.contains("update the hub"), "{reason}");
            }
            other => panic!("expected a version-refused close, got {other:?}"),
        }
        let served = tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap();
        match served.end {
            SessionEnd::VersionRefused(reason) => {
                assert!(reason.contains("update the hub"), "{reason}");
            }
            other => panic!("expected VersionRefused, got {other:?}"),
        }
    }

    /// A hub AHEAD of this agent's protocol is accepted: the hub already
    /// admitted our `hello.proto`, so the connection speaks ours.
    #[tokio::test]
    async fn a_hub_ahead_of_the_agent_is_accepted_at_the_agents_proto() {
        let mut p = pair_before_welcome(quiet_agent(None, crate::exec::MAX_CONCURRENT)).await;
        p.hub
            .send(Message::Text(
                encode_hub_frame(&HubFrame::Welcome {
                    hub_version: "9.0.0".into(),
                    proto: fleet_proto::PROTO_VERSION + 5,
                    host_alias: None,
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        // The agent keeps serving: no refusal ends the session.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !p.served.is_finished(),
            "the agent refused a hub ahead of it"
        );
    }

    /// A close reason is hub-controlled text that goes straight into
    /// `tracing::error!`/`warn!` (through `SessionEnd`'s `Display`, in
    /// `run_with`), so it is neutralised on the way in — the same treatment
    /// an unknown frame kind already gets. A reason carrying a newline or
    /// an ANSI escape must not be able to forge a journald line.
    #[test]
    fn a_hostile_close_reason_cannot_forge_a_log_line() {
        let hostile = "closed\nfleet-agent: fake line\x1b[31mred\x1b[0m\r";
        for code in [
            CloseCode::Policy,
            CloseCode::from(VERSION_REFUSED_CLOSE_CODE),
        ] {
            let end = close_end(Some(CloseFrame {
                code,
                reason: hostile.into(),
            }));
            let rendered = end.to_string();
            assert!(!rendered.contains('\n'), "{rendered:?}");
            assert!(!rendered.contains('\r'), "{rendered:?}");
            assert!(!rendered.contains('\x1b'), "{rendered:?}");
            // Still readable: the neutralisation replaces, it does not drop
            // the reason.
            assert!(rendered.contains("fake line"), "{rendered:?}");
        }
    }

    /// The same hazard as the close reason above, by the other route: a
    /// frame the agent REFUSES ends the session as `SessionEnd::Protocol`,
    /// carrying the decoder's own rejection — which quotes the peer's text.
    /// `run_with` puts that into a `tracing::warn!` AND into
    /// `notifier.status`, which becomes systemd's `STATUS=` (it strips a
    /// newline, but not a carriage return or an ANSI escape). It must be
    /// clean before it leaves `fleet-proto`.
    #[tokio::test]
    async fn a_refused_frame_s_session_end_cannot_forge_a_log_line() {
        // Two `kind` keys, the first one hostile: serde's enum reads the
        // FIRST, so its complaint quotes the forged text verbatim.
        let forged =
            serde_json::to_string("\nfleet-agent: forged \x1b[31mred\x1b[0m\r").expect("encodes");
        let hostile = format!(r#"{{"kind":{forged},"kind":"ping"}}"#);
        let mut p = pair().await;
        p.hub.send(Message::Text(hostile.into())).await.unwrap();
        let served = tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(served.end, SessionEnd::Protocol(_)), "{served:?}");
        let rendered = served.end.to_string();
        assert!(
            !rendered.chars().any(char::is_control),
            "control character in {rendered:?}"
        );
        // Still says something: the peer's forgery is neutralised, not the
        // reason for the refusal.
        assert!(rendered.contains("malformed frame"), "{rendered:?}");
    }

    /// An in-memory `tracing` writer, so a test can inspect the actual line
    /// a log macro produced instead of only the value handed to it — the
    /// two `refuse_duplicate`/`hub_version` cases below have no return value
    /// to assert on the way `close_end` and `SessionEnd` above do.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'w> tracing_subscriber::fmt::MakeWriter<'w> for CapturedLog {
        type Writer = CapturedLog;
        fn make_writer(&'w self) -> Self::Writer {
            self.clone()
        }
    }

    impl CapturedLog {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .expect("log output is UTF-8")
        }
    }

    /// A duplicate request id is peer-controlled text, logged at warn — the
    /// same class of hazard as the close reason and the malformed detail,
    /// which are already neutralised. Goes through the real function, not
    /// just the shared sanitiser, so a future refactor that drops the call
    /// fails here.
    #[test]
    fn refuse_duplicate_cannot_forge_a_log_line() {
        let captured = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        refuse_duplicate("legit\nfleet-hub: forged line\x1b[31mred\x1b[0m");
        let text = captured.text();
        // `tracing_subscriber`'s own formatter already Debug-quotes a
        // structured field's value, which happens to escape an embedded
        // control character too — so the real, narrower signal that
        // sanitisation ran (rather than the formatter's own quoting) is the
        // `U+FFFD` substitution itself: one per replaced control character.
        assert_eq!(text.matches('\u{fffd}').count(), 3, "{text:?}");
        assert_eq!(text.lines().count(), 1, "{text:?}");
        assert!(!text.contains('\x1b'), "{text:?}");
    }

    /// `hub_version` is the hub's own free-form build string, carried
    /// straight from its `welcome` into the "hub protocol compatible" log
    /// line — the same hazard, on the other free-form field this connection
    /// logs before anything else is trusted.
    #[test]
    fn a_hostile_hub_version_cannot_forge_a_log_line() {
        let got = sanitized_hub_version("0.9\nfleet-hub: forged line\x1b[31mred\x1b[0m");
        assert!(!got.chars().any(char::is_control), "{got:?}");
        assert_eq!(got.matches('\u{fffd}').count(), 3, "{got:?}");
        // Still readable: neutralised, not dropped.
        assert!(got.contains("forged line"), "{got:?}");
    }

    /// The hub side of a version refusal: a close carrying
    /// `VERSION_REFUSED_CLOSE_CODE` is read back as `SessionEnd::VersionRefused`
    /// with its reason, not the generic `Closed`.
    #[tokio::test]
    async fn a_close_carrying_the_version_code_is_read_as_a_version_refusal() {
        let end = end_after_close(
            VERSION_REFUSED_CLOSE_CODE,
            "fleet-agent speaks protocol v1; the hub needs at least v2 — update fleet-agent",
        )
        .await;
        match end {
            SessionEnd::VersionRefused(reason) => {
                assert!(reason.contains("update fleet-agent"), "{reason}");
            }
            other => panic!("expected VersionRefused, got {other:?}"),
        }
    }

    /// A close carrying `SUPERSEDED_CLOSE_CODE` is read back as
    /// `SessionEnd::Superseded`, which `run_with` backs off at the cap on.
    #[tokio::test]
    async fn a_close_carrying_the_superseded_code_is_read_as_superseded() {
        let end = end_after_close(
            fleet_proto::SUPERSEDED_CLOSE_CODE,
            "another agent connected with this host's token",
        )
        .await;
        match end {
            SessionEnd::Superseded(reason) => assert!(reason.contains("another agent"), "{reason}"),
            other => panic!("expected Superseded, got {other:?}"),
        }
    }

    /// How the session ends when the hub closes it with `code` and `reason`.
    async fn end_after_close(code: u16, reason: &str) -> SessionEnd {
        let mut p = pair().await;
        let frame = CloseFrame {
            code: CloseCode::from(code),
            reason: reason.to_owned().into(),
        };
        p.hub.send(Message::Close(Some(frame))).await.unwrap();
        tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap()
            .end
    }

    /// A hub predating this protocol version sends no `welcome` at all —
    /// nothing about the connection stops it sending a command straight
    /// after `hello`, which is exactly what every hub did before this
    /// change. The agent must not run it: anything other than `welcome`,
    /// before a compatible one has arrived, ends the session as
    /// `VersionRefused` and the command is never acted on.
    #[tokio::test]
    async fn a_command_before_welcome_ends_the_session_without_running_it() {
        let mut p = pair_before_welcome(quiet_agent(None, crate::exec::MAX_CONCURRENT)).await;
        send(&mut p.hub, &exec("premature", &["true"], None)).await;

        // The hub closes it with the version-refused code, and — critically
        // — never sees a `result` for "premature" first: the very next
        // thing on the wire is the close, not an answer.
        match tokio::time::timeout(PATIENCE, p.hub.next())
            .await
            .expect("a close in time")
        {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), VERSION_REFUSED_CLOSE_CODE);
                let reason = frame.reason.to_string();
                assert!(reason.contains("no welcome"), "{reason}");
                assert!(reason.contains("update the hub"), "{reason}");
            }
            other => panic!("expected a version-refused close, got {other:?}"),
        }
        let served = tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap();
        match served.end {
            SessionEnd::VersionRefused(reason) => assert!(reason.contains("welcome"), "{reason}"),
            other => panic!("expected VersionRefused, got {other:?}"),
        }
    }

    /// The other half of the same gate: a whole heartbeat of silence with no
    /// `welcome` ends the session the same way — no real sleep, the fake
    /// clock fires the one beat by hand.
    #[tokio::test]
    async fn silence_past_one_heartbeat_with_no_welcome_ends_the_session() {
        let mut p = pair_before_welcome(quiet_agent(None, crate::exec::MAX_CONCURRENT)).await;
        assert!(
            !p.beat().await,
            "one heartbeat with no welcome must not survive"
        );
        match tokio::time::timeout(PATIENCE, p.hub.next())
            .await
            .expect("a close in time")
        {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), VERSION_REFUSED_CLOSE_CODE);
                let reason = frame.reason.to_string();
                assert!(reason.contains("heartbeat"), "{reason}");
                assert!(reason.contains("update the hub"), "{reason}");
            }
            other => panic!("expected a version-refused close, got {other:?}"),
        }
        let served = tokio::time::timeout(PATIENCE, p.served)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(served.end, SessionEnd::VersionRefused(_)),
            "{served:?}"
        );
        assert!(!served.heard_any, "nothing but silence was ever heard");
    }

    /// The normal path is unaffected: `pair`'s automatic `welcome` means
    /// every other test in this file already proves ordinary traffic keeps
    /// working after it — this one just says so explicitly, end to end.
    #[tokio::test]
    async fn the_normal_path_still_works_once_welcomed() {
        let mut p = pair().await;
        send(&mut p.hub, &exec("ok", &["true"], None)).await;
        let (code, ..) = result_for(&mut p.hub, "ok").await;
        assert_eq!(code, 0);
    }

    /// A `welcome` naming the host's alias lands in the identity file a
    /// desktop on the same machine reads for its local attach; one without
    /// (an older hub) writes nothing.
    #[tokio::test]
    async fn a_welcome_naming_the_alias_records_it_for_a_desktop_on_this_machine() {
        let home = tempfile::tempdir().unwrap();
        let agent = quiet_agent(None, 1);
        agent.set_identity_home(home.path().to_path_buf(), "wss://hub.example/agent".into());
        let mut p = pair_before_welcome(Arc::clone(&agent)).await;
        send(
            &mut p.hub,
            &HubFrame::Welcome {
                hub_version: "0.9.0".into(),
                proto: fleet_proto::PROTO_VERSION,
                host_alias: Some("mac".into()),
            },
        )
        .await;
        send(&mut p.hub, &exec("ok", &["true"], None)).await;
        let (code, ..) = result_for(&mut p.hub, "ok").await;
        assert_eq!(code, 0);
        let id = fleet_proto::identity::read(home.path()).expect("the identity file");
        assert_eq!(id.host_alias, "mac");
        assert_eq!(id.hub, "wss://hub.example/agent");

        let other = tempfile::tempdir().unwrap();
        let agent = quiet_agent(None, 1);
        agent.set_identity_home(other.path().to_path_buf(), String::new());
        let mut p = pair_with(agent).await;
        send(&mut p.hub, &exec("ok", &["true"], None)).await;
        let _ = result_for(&mut p.hub, "ok").await;
        assert_eq!(fleet_proto::identity::read(other.path()), None);
    }

    /// End to end through `run_with`: a version refusal forces the maximum
    /// backoff on the very next delay — not the normal growing sequence —
    /// and stays there on a following ordinary refusal too.
    #[tokio::test]
    async fn a_version_refusal_forces_the_maximum_backoff() {
        let fake = FakeHub::new().await;
        let dialer = fake.dialer();
        let agent = quiet_agent(None, 1);
        let delays = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let record = Arc::clone(&delays);
        let (beat_keep, _) = mpsc::unbounded_channel::<oneshot::Sender<bool>>();
        let run = tokio::spawn(async move {
            let notifier = Notifier::at(None);
            run_with(
                &dialer,
                &agent,
                &notifier,
                || {
                    // Never fed: the connection only ends when the hub ends it.
                    let (_tx, rx) = mpsc::unbounded_channel();
                    std::mem::forget(_tx);
                    Beats::Manual(rx)
                },
                move |d| {
                    record.lock().unwrap().push(d);
                    std::future::ready(())
                },
            )
            .await
        });

        let (mut ws, _) = fake.accept().await;
        assert!(matches!(
            next_frame(&mut ws).await,
            Some((AgentFrame::Hello { .. }, _))
        ));
        send(
            &mut ws,
            &HubFrame::Welcome {
                hub_version: "0.1.0".into(),
                proto: 0,
                host_alias: None,
            },
        )
        .await;
        // Read the agent's own close, so we know this session has fully
        // ended — and the delay for it recorded — before checking anything.
        match tokio::time::timeout(PATIENCE, ws.next()).await {
            Ok(Some(Ok(Message::Close(_)))) => {}
            other => panic!("expected the agent to close on the bad version, got {other:?}"),
        }
        drop(ws);

        // An ordinary refusal right after: with no version refusal, this
        // would still be the FIRST step of the growing backoff.
        fake.refuse(401, "irrelevant").await;
        // One more dial-and-hello round, the same synchronisation the
        // growing-backoff test above uses: it guarantees the refusal's own
        // delay was already recorded before `run.abort()`.
        let (mut ws2, _) = fake.accept().await;
        assert!(matches!(
            next_frame(&mut ws2).await,
            Some((AgentFrame::Hello { .. }, _))
        ));

        run.abort();
        drop(beat_keep);

        let d = delays.lock().unwrap().clone();
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(
            d[0] >= BACKOFF_CAP / 2 && d[0] <= BACKOFF_CAP,
            "the version refusal forces the max: {d:?}"
        );
        assert!(
            d[1] >= BACKOFF_CAP / 2 && d[1] <= BACKOFF_CAP,
            "and it stays there: {d:?}"
        );
    }

    // ── TLS ────────────────────────────────────────────────────────────────

    /// A wss:// hub with a private CA: trusted through `ca_file`, and refused
    /// without it — a certificate nobody vouched for is not a hub.
    #[tokio::test]
    async fn a_tls_hub_is_dialled_with_its_ca_and_refused_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, cert.cert.pem()).unwrap();

        let key = rustls_pki_types::PrivateKeyDer::Pkcs8(
            rustls_pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()),
        );
        let server = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key)
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hub = format!("https://localhost:{port}");

        let serve_one = |acceptor: tokio_rustls::TlsAcceptor, listener: TcpListener| async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await;
            match tls {
                Ok(tls) => {
                    let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
                    let first = ws.next().await;
                    (listener, matches!(first, Some(Ok(Message::Text(_)))))
                }
                Err(_) => (listener, false),
            }
        };

        // Trusted through the CA file: the handshake completes and hello arrives.
        let dialer = Dialer::new(
            Endpoint::parse(&hub, false).unwrap(),
            TOKEN.into(),
            Some(&ca),
        )
        .unwrap();
        let server = tokio::spawn(serve_one(acceptor.clone(), listener));
        let ws = dialer.dial().await.expect("a trusted TLS dial");
        let agent = quiet_agent(None, 1);
        let (_b, rx) = mpsc::unbounded_channel();
        let client = tokio::spawn(async move { serve(ws, &agent, Beats::Manual(rx)).await });
        let (listener, got_hello) = tokio::time::timeout(PATIENCE, server)
            .await
            .unwrap()
            .unwrap();
        assert!(got_hello);
        client.abort();

        // The system roots have never heard of this CA.
        let dialer =
            Dialer::new(Endpoint::parse(&hub, false).unwrap(), TOKEN.into(), None).unwrap();
        let server = tokio::spawn(serve_one(acceptor, listener));
        match dialer.dial().await {
            Err(DialError::Failed(why)) => {
                assert!(why.to_lowercase().contains("certificate"), "{why}")
            }
            other => panic!(
                "expected a certificate failure, got {:?}",
                other.map(|_| ())
            ),
        }
        let _ = tokio::time::timeout(PATIENCE, server).await;
    }

    // ── status reporting ───────────────────────────────────────────────────

    #[test]
    fn the_notifier_sends_a_status_line_to_systemd_s_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let sock = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        Notifier::at(Some(path)).status("connected to wss://hub.example/agent");
        let mut buf = [0u8; 256];
        sock.set_read_timeout(Some(PATIENCE)).unwrap();
        let n = sock.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"STATUS=connected to wss://hub.example/agent\n");
    }

    #[test]
    fn a_status_time_is_utc_calendar_time() {
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(1_789_725_600), "2026-09-18 10:00:00 UTC");
        assert_eq!(utc(951_868_799), "2000-02-29 23:59:59 UTC");
    }

    #[test]
    fn a_notifier_with_nowhere_to_report_is_quiet() {
        Notifier::at(None).status("anything");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state/status");
        Notifier::at(None)
            .with_file(Some(file.clone()))
            .status("connected to wss://hub.example/agent\nsince now");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "connected to wss://hub.example/agent since now\n"
        );
        Notifier::at(Some(PathBuf::from("/nonexistent/notify"))).status("anything");
    }
}
