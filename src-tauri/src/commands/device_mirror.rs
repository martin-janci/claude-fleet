//! The device mirror's desktop commands. They run on THIS machine in both
//! modes (scrcpy is a local window), and only the device lookup and its
//! claim go through `routed` (the hub's `debug_devices` tool when paired).

use super::debug_devices::{routed, ClaimDebugDeviceArgs, DebugDeviceArgs};
use crate::backend::FleetBackend;
use fleet_core::ipc_error::{codes, IpcError};
use fleet_core::relay::ssh::SshDialer;
use fleet_core::service::debug_devices::{Asker, DebugDevice};
use fleet_core::service::device_mirror::{
    self as mirror, Lease, MirrorInfo, Mirrors, OwnedLease, Remote,
};
use fleet_core::ssh::{SshClient, SshExec};
use fleet_core::store::Store;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tauri::State;

/// What Mirror answers, in the page's *Output* result shape.
#[derive(Debug, Clone, Serialize)]
pub struct MirrorStarted {
    pub title: String,
    pub output: String,
    pub exit_code: i32,
    pub truncated: bool,
}

/// The device's claim, taken and renewed through the routed claim command
/// (the hub's when paired), released when the mirror ends.
struct DesktopLease {
    backend: Arc<FleetBackend>,
    store: Arc<Mutex<Store>>,
    ssh: Arc<SshClient>,
    id: i64,
}

/// The holder string a standalone desktop's claim records; on a hub the
/// inventory says whose the claim is (`claimed_by_you`).
fn local_holder(backend: &FleetBackend) -> Option<String> {
    backend.hub().is_none().then(|| Asker::desktop().holder)
}

#[async_trait::async_trait]
impl Lease for DesktopLease {
    async fn renew(&self) -> Result<(), IpcError> {
        routed::claim_debug_device(
            &self.backend,
            &self.store,
            ClaimDebugDeviceArgs {
                id: self.id,
                note: Some("scrcpy mirror".into()),
                claim_s: Some(mirror::CLAIM_SECS),
                queue: None,
            },
        )
        .await
        .map(|_| ())
    }

    async fn release(&self) {
        // Only a claim that is still this desktop's (w15-3). A lookup that
        // fails leaves the claim to lapse on its own rather than risk
        // clearing another holder's.
        match device(&self.backend, &self.store, &self.ssh, self.id).await {
            Ok(d) if mirror::may_release(&d, local_holder(&self.backend).as_deref()) => {}
            Ok(_) => return,
            Err(e) => {
                tracing::warn!(device = self.id, error = %e, "device mirror: the claim was not released (lookup failed)");
                return;
            }
        }
        if let Err(e) = routed::release_debug_device(
            &self.backend,
            &self.store,
            DebugDeviceArgs { id: self.id },
        )
        .await
        {
            tracing::warn!(device = self.id, error = %e, "device mirror: releasing the claim failed");
        }
    }
}

/// The device as the debug devices inventory has it: this machine's
/// standalone, the hub's when paired. Only this lookup and the claim go
/// through `routed`; the mirror itself runs here in both modes.
async fn device(
    backend: &FleetBackend,
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<SshClient>,
    id: i64,
) -> Result<DebugDevice, IpcError> {
    routed::list_debug_devices(backend, store, ssh)
        .await?
        .into_iter()
        .find(|d| d.id == id)
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("no debug device {id}")))
}

#[tauri::command]
pub async fn start_device_mirror(
    args: DebugDeviceArgs,
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
    ssh: State<'_, Arc<SshClient>>,
    mirrors: State<'_, Arc<Mirrors>>,
) -> Result<MirrorStarted, IpcError> {
    let d = device(&backend, &store, &ssh, args.id).await?;
    mirror::validate(&d)?;
    // Everything that refuses without touching the host runs before the
    // claim, so a refusal costs no claim-and-release round trip.
    mirror::choose_route(&d.host, backend.hub().is_none())?;
    // This machine's ssh has no route to an agent host's adb server, and a
    // WSL distribution is reached through wsl.exe, not `ssh -W`.
    if ssh.routes_through_agent(&d.host) {
        return Err(IpcError::new(
            codes::E_NO_ROUTE,
            format!(
                "{} is an agent host; mirroring it needs the hub relay, which this version does not have yet",
                d.host
            ),
        ));
    }
    if fleet_core::wsl::is_wsl_host(&d.host) {
        return Err(IpcError::new(
            codes::E_NO_ROUTE,
            format!(
                "{} is a WSL host, which has no ssh route for the mirror's relays; mirroring it needs the hub relay, which this version does not have yet",
                d.host
            ),
        ));
    }
    // Before the claim: a second click must not re-claim a device whose
    // claim the running mirror holds.
    if mirrors.is_mirrored(d.id) {
        return Err(IpcError::new(
            codes::E_EXISTS,
            format!("{} is already mirrored", d.title),
        ));
    }
    let home = fleet_core::home::home_dir().unwrap_or_default();
    let tools = mirror::tools::find(&|k| std::env::var(k).ok(), &home)?;
    // Whether the claim is already ours: the inventory says so (the hub's
    // own word when paired, w15-2; a paired client's name is stored locally
    // and can go stale, so it is never compared here).
    let pre_held = mirror::held_by(&d, local_holder(&backend).as_deref());
    let lease = Arc::new(OwnedLease::new(
        Arc::new(DesktopLease {
            backend: backend.inner().clone(),
            store: store.inner().clone(),
            ssh: ssh.inner().clone(),
            id: d.id,
        }),
        pre_held,
    ));
    lease.renew().await?; // takes the claim; E_CONFLICT names another holder
    let exec: Arc<dyn SshExec> = ssh.inner().clone();
    let remote = Remote {
        dialer: Arc::new(SshDialer::new(ssh.inner().as_ref().clone())),
        ssh: exec,
    };
    let info = mirrors
        .start(&d, backend.hub().is_none(), tools, remote, lease)
        .await?;
    Ok(MirrorStarted {
        title: format!("Mirroring {}", info.title),
        output: format!(
            "A scrcpy window shows {} from {} (route: {}). Close it, or use Stop mirror, to end.",
            info.title,
            info.host,
            match info.route {
                mirror::Route::Local => "local",
                mirror::Route::Ssh => "ssh",
            },
        ),
        exit_code: 0,
        truncated: false,
    })
}

#[tauri::command]
pub async fn stop_device_mirror(
    args: DebugDeviceArgs,
    mirrors: State<'_, Arc<Mirrors>>,
) -> Result<(), IpcError> {
    mirrors.stop(args.id).await
}

#[tauri::command]
pub async fn list_device_mirrors(
    mirrors: State<'_, Arc<Mirrors>>,
) -> Result<Vec<MirrorInfo>, IpcError> {
    Ok(mirrors.list())
}
