//! The real [`FleetTasks`]: the only place in the app that spawns one of the
//! three fleet-owning background tasks.
//!
//! It lives here rather than in `lib.rs`'s setup closure for one reason —
//! nothing can test that closure, because it needs a live `tauri::App`. With
//! the spawns here and the decision in [`crate::backend::startup`], both are
//! reachable: the decision by a unit test with a recording double, and this
//! file by a test asserting `lib.rs` names none of the three.
//!
//! Every field is a handle the app already built; this struct only holds them
//! so the three `&self` methods can reach them. Cloning an `Arc` per call is
//! what makes `&self` possible, and each of these runs at most once per
//! process anyway.

use crate::app_events::AppHandleEventBus;
use crate::backend::connection::{ConnectionReporter, ConnectionView, HubConnectionStatus};
use crate::backend::events::{
    spawn_event_bridge, spawn_extra_fleet_bridge, EventBridge, HubResync, HubSse, RealDelay,
};
use crate::backend::remote::HubBackend;
use crate::backend::report::{spawn_report_flusher, ReportFlusher};
use crate::backend::startup::FleetTasks;
use crate::backend::RemoteConfig;
use crate::bootstrap::mcp::maybe_start_mcp;
use fleet_core::events::EventBus;
use fleet_core::service::account_usage::UsageCache;
use fleet_core::service::catalog::scan_tick::spawn_catalog_scan_tick;
use fleet_core::service::local_sync::{spawn_local_sync_tick, LocalSync};
use fleet_core::service::tick::{spawn_account_usage_tick, spawn_reconcile_tick};
use fleet_core::service::trackers::sync::spawn_tracker_sync;
use fleet_core::service::tunnel::TunnelSupervisor;
use fleet_core::store::Store;
use fleet_core::{cancel, mcp, ssh};
use std::sync::{Arc, Mutex};

pub(crate) struct RealFleetTasks {
    pub app: tauri::AppHandle,
    pub store: Arc<Mutex<Store>>,
    pub ssh: Arc<ssh::SshClient>,
    pub reg: Arc<cancel::CancellationRegistry>,
    pub tunnels: Arc<TunnelSupervisor>,
    pub guards: mcp::McpGuards,
    pub usage_cache: Arc<Mutex<UsageCache>>,
    pub local_sync: Arc<LocalSync>,
    pub bus: Arc<dyn EventBus>,
    /// The same bus, concretely. The hub event bridge hands it
    /// `(&'static str, Value)` pairs directly — the trait object above only
    /// exposes `emit(&RowChange)`, and remote mode has no local row to build
    /// a `RowChange` from. Both ends feed one channel; see
    /// `app_events::AppHandleEventBus`.
    pub frontend: Arc<AppHandleEventBus>,
    /// `Some` only when this app is a window onto a hub.
    pub remote: Option<RemoteConfig>,
    /// Cancelled when the app stops, so the bridge's socket does not hold a
    /// shutdown open.
    pub shutdown: tokio_util::sync::CancellationToken,
    /// Where the bridge reports whether its stream is up; managed state, so
    /// the `hub_connection` command reads the same value.
    pub hub_link: Arc<HubConnectionStatus>,
}

impl FleetTasks for RealFleetTasks {
    /// Start the MCP control API if the user has enabled it (off by default).
    /// Reuses the same Store / SshClient / registry as the UI.
    ///
    /// Task 5: closes every unresolved `session_move_waiting` as
    /// `hub_restarted` first — a waiter lives only in this process's memory,
    /// so a reopened desktop cannot still be honouring one from before this
    /// launch. This is the first of the three `Backend::Local` starts
    /// (`start_background_tasks` calls this method, then
    /// `start_reconcile_tick`, then `start_account_usage_tick`), and
    /// `maybe_start_mcp` below binds and starts serving the control API
    /// synchronously before returning — so the sweep must run before this
    /// call, not merely before this method returns, or a tool call landing
    /// the instant the listener binds could register a new wait the sweep
    /// then races. Logged, never fatal: a poisoned store here is a
    /// pre-existing problem the rest of startup already has to tolerate.
    fn start_control_api(&self) {
        match fleet_core::service::move_session::wait::sweep_unresolved_waits(&self.store) {
            Ok(0) => {}
            Ok(n) => tracing::info!("closed {n} stale move-wait(s) as hub_restarted at startup"),
            Err(e) => tracing::warn!("sweep_unresolved_waits at startup failed: {e}"),
        }
        // w17-2: the runs whose start prompt the last launch never typed.
        match fleet_core::service::work::resume::sweep_undelivered_run_prompts(
            &self.store,
            &self.ssh,
        ) {
            0 => {}
            n => tracing::info!("failed {n} run(s) whose prompt a restart left untyped"),
        }
        maybe_start_mcp(
            &self.app,
            &self.store,
            &self.ssh,
            &self.reg,
            &self.tunnels,
            &self.guards,
        );
    }

    /// Task H: proactive background reconcile tick. A Tauri-runtime spawned
    /// interval drives `service::sessions::reconcile_now` on the same managed
    /// Store/SshClient the commands use, so fleet state stays fresh without
    /// the UI having to poll. Reconcile is Tauri-free (events flow through the
    /// store's EventBus), so the loop needs no AppHandle. Interval comes from
    /// settings (`reconcile.interval_secs`, default 20; 0 disables). A
    /// `try_lock` guard skips a tick if the previous reconcile is still
    /// running so slow passes can't stack.
    ///
    /// The desktop's shutdown path (`lib.rs`'s window-close handler) calls
    /// `ssh.shutdown_all()` directly without awaiting this task, so passing
    /// `self.shutdown` here would let that path tear down SSH masters out
    /// from under an in-flight pass — the same defect issue #144 fixed on the
    /// hub. A token that is never cancelled keeps that (pre-existing, out of
    /// scope here) desktop behaviour unchanged.
    fn start_reconcile_tick(&self) {
        let _ = spawn_reconcile_tick(
            Arc::clone(&self.store),
            Arc::clone(&self.ssh),
            tokio_util::sync::CancellationToken::new(),
        );
    }

    /// Independent 60s account-usage poll loop. Deliberately separate
    /// from the reconcile tick above (which `reconcile.interval_secs=0` can
    /// disable entirely) so usage keeps polling on its own cadence;
    /// `service::account_usage`'s 5-minute floor still caps real requests to
    /// one per account.
    ///
    /// Never cancelled, for the same reason as `start_reconcile_tick` above.
    ///
    /// `std::mem::drop`, not `let _ =`: the return is a `JoinHandle`, which
    /// is itself a `Future`, and clippy's `let_underscore_future` flags
    /// binding one to `_` as likely-accidental. The task is already running
    /// on its own regardless — this line only decides not to keep a handle
    /// to it.
    fn start_account_usage_tick(&self) {
        std::mem::drop(spawn_account_usage_tick(
            Arc::clone(&self.store),
            Arc::clone(&self.ssh),
            Arc::clone(&self.usage_cache),
            Arc::clone(&self.bus),
            tokio_util::sync::CancellationToken::new(),
        ));
    }

    /// The tracker sync tick (work graph M3.3): `work.sync_interval_secs`,
    /// `0` = off. Never cancelled, for the same reason as the reconcile tick.
    fn start_tracker_sync(&self) {
        // `via_host` / `via_cli` trackers (M6) run on a host over this
        // desktop's SSH; installed here, where only a standalone desktop
        // (never a paired one) gets.
        fleet_core::service::trackers::install_default_net(
            fleet_core::service::trackers::TrackerNet::real(Some(
                Arc::clone(&self.ssh) as Arc<dyn fleet_core::ssh::SshExec>
            )),
        );
        std::mem::drop(spawn_tracker_sync(
            Arc::clone(&self.store),
            fleet_core::service::trackers::default_net(),
            tokio_util::sync::CancellationToken::new(),
        ));
    }

    /// The catalog scan tick (Assets S1a): `catalog.scan_check_secs`, `0` =
    /// off. Fleet-owning, like the tracker sync above.
    fn start_catalog_scan_tick(&self) {
        std::mem::drop(spawn_catalog_scan_tick(
            Arc::clone(&self.store),
            Arc::clone(&self.ssh),
            tokio_util::sync::CancellationToken::new(),
        ));
    }

    /// The missions' loop (orchestration O4–O8), each mission under its
    /// lease; `orchestrator.enabled` is its kill switch. The routines'
    /// scheduler (redesign 8.5) starts with it: the same fleet-owning
    /// automation, each routine under its lease, stopped by Pause all.
    fn start_mission_tick(&self) {
        std::mem::drop(fleet_core::service::routines::spawn_routine_tick(
            fleet_core::service::routines::Deps::live(
                Arc::clone(&self.store),
                Arc::clone(&self.ssh),
                Arc::clone(&self.reg),
            ),
            tokio_util::sync::CancellationToken::new(),
        ));
        std::mem::drop(fleet_core::service::work::orchestrate::spawn_mission_tick(
            fleet_core::service::work::orchestrate::Deps {
                store: Arc::clone(&self.store),
                ssh: Arc::clone(&self.ssh),
                reg: Arc::clone(&self.reg),
                net: fleet_core::service::trackers::default_net(),
            },
            tokio_util::sync::CancellationToken::new(),
        ));
    }

    /// Local workspace sync's pass tick, until the app quits.
    fn start_local_sync_tick(&self) {
        spawn_local_sync_tick(&self.local_sync, self.shutdown.clone());
    }

    /// Follow the hub's `GET /events` and re-emit every frame as the
    /// frontend event a local `RowChange` would have produced.
    ///
    /// The only background task a hub client runs, and the reason it is not
    /// optional: in remote mode nothing local mutates, so the local event bus
    /// never fires and the UI would render whatever it listed at startup and
    /// then sit frozen.
    fn start_event_bridge(&self) {
        let Some(cfg) = self.remote.clone() else {
            // `start_background_tasks` only calls this in remote mode; a
            // standalone app reaching here would be a routing bug, not a
            // reason to open a socket to nowhere.
            tracing::error!("[hub events] asked to bridge events with no hub configured");
            return;
        };
        // Watched like the commands' own client: the resync is a re-list of
        // every row, so it must not run against a hub whose wire contract
        // this build cannot read either. `pump` reports `Connected` before it
        // asks for one, so the gate is open by the time it does.
        let hub = Arc::new(
            HubBackend::new(cfg.clone())
                .watching(Arc::clone(&self.hub_link) as Arc<dyn ConnectionView>),
        );
        // A host the hub removes takes this desktop's own local workspace
        // links to it out of sync (review w02-7): one sink for the live
        // frames and for the resync's "gone" aliases.
        let sink: Arc<dyn crate::backend::events::RemoteEventSink> =
            Arc::new(crate::backend::events::PausingSink::new(
                Arc::clone(&self.frontend) as Arc<dyn crate::backend::events::RemoteEventSink>,
                Arc::clone(&self.store),
            ));
        let bridge = EventBridge::new(
            Arc::new(HubSse::new(cfg)),
            Arc::clone(&sink),
            Arc::new(HubResync::new(hub, sink)),
            Arc::new(RealDelay),
            self.shutdown.clone(),
        )
        // The disconnected banner's signal; the same status `hub_connection`
        // answers from.
        .reporting_to(Arc::clone(&self.hub_link) as Arc<dyn ConnectionReporter>)
        // The banner's "Retry now" (`hub_retry_now`).
        .waking_on(self.hub_link.retry_handle());
        spawn_event_bridge(bridge);
    }

    /// Flush `fleet_core::logging::report_ring()` to the hub's `POST
    /// /report`, and send this app's log to `POST /log` when the self debug
    /// agent asks for it (`fleet_core::service::client_logs`). The only
    /// other background tasks a hub client runs; `start_background_tasks`
    /// gates both behind `CLAUDE_FLEET_HUB_REPORTS`.
    fn start_report_flusher(&self) {
        let Some(cfg) = self.remote.clone() else {
            tracing::error!("[report] asked to flush reports with no hub configured");
            return;
        };
        let transport = HubBackend::new(cfg.clone()).transport();
        let poller = fleet_core::service::client_logs::LogPoller {
            url: format!("{}/log", cfg.base_url),
            token: cfg.token.clone(),
            app: format!("desktop {}", fleet_core::app_version::get()),
            transport: Arc::clone(&transport),
            dir: fleet_core::logging::active_log_dir().map(std::path::Path::to_path_buf),
        };
        fleet_core::rt::spawn(poller.run(self.shutdown.clone()));
        spawn_report_flusher(
            ReportFlusher::new(cfg, transport, fleet_core::logging::report_ring()),
            self.shutdown.clone(),
        );
    }
}

/// The real [`FleetLinks`](crate::backend::fleets::FleetLinks): one event
/// bridge per extra fleet (multi-hub design D4), built exactly like the
/// primary's in [`RealFleetTasks::start_event_bridge`] — its own SSE stream,
/// its own resync client, its own status — but writing into that fleet's
/// tagged sink and stopped by that fleet's own cancellation token.
///
/// Not part of [`FleetTasks`]: an extra fleet is never this process's to own,
/// so whether to follow it does not depend on the launch-time `Backend`.
pub(crate) struct ExtraFleetLinks;

impl crate::backend::fleets::FleetLinks for ExtraFleetLinks {
    fn follow(
        &self,
        fleet: &str,
        cfg: RemoteConfig,
        hub: Arc<HubBackend>,
        sink: Arc<dyn crate::backend::events::RemoteEventSink>,
        status: Arc<HubConnectionStatus>,
        cancel: tokio_util::sync::CancellationToken,
    ) {
        tracing::info!(fleet, url = %cfg.base_url, "[fleets] following an extra fleet");
        let bridge = EventBridge::new(
            Arc::new(HubSse::new(cfg).with_kinds(crate::backend::fleets::EXTRA_FLEET_KINDS)),
            Arc::clone(&sink),
            Arc::new(HubResync::new(hub, sink).rows_only()),
            Arc::new(RealDelay),
            cancel,
        )
        .reporting_to(Arc::clone(&status) as Arc<dyn ConnectionReporter>)
        .waking_on(status.retry_handle());
        spawn_extra_fleet_bridge(bridge);
    }
}

/// The real [`FleetTokens`](crate::backend::fleets::FleetTokens): each extra
/// fleet's own OS secret-store item (`hub-client-token.<id>`), read with the
/// same bound as the primary's so a locked keychain marks that fleet unusable
/// instead of hanging the thread that asked.
pub(crate) struct OsFleetTokens {
    pub data_dir: std::path::PathBuf,
}

impl crate::backend::fleets::FleetTokens for OsFleetTokens {
    fn for_fleet(&self, fleet: &str) -> Arc<dyn crate::backend::TokenStore> {
        Arc::new(crate::backend::token_store::BoundedTokenStore::new(
            Arc::new(crate::backend::OsTokenStore::for_fleet(
                self.data_dir.clone(),
                fleet,
            )),
            crate::backend::token_store::KEYCHAIN_WAIT,
        ))
    }
}
