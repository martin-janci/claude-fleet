//! Debug devices (`docs/debug-devices.md`): Android phones and emulators,
//! iOS simulators and iOS devices attached to the fleet's hosts, set up once
//! on the host they are plugged into and used from any session they are
//! visible to.
//!
//! - **Inventory.** A scan runs [`scripts::scan_script`] on a host and
//!   records what it found (`store::debug_devices`). A device that
//!   disappears stays as `missing`, with its label and sharing, until a
//!   person forgets it. [`list`] is cache-first: it answers the stored rows
//!   and rescans hosts whose last scan is older than [`STALE_SECS`] in the
//!   background.
//! - **Reach.** A person (the master, a paired device) sees the devices of
//!   every host its org scope sees. A host's own Claude (a per-host token)
//!   sees its host's devices, and a device a person marked `shared` on any
//!   host of the same org. Nothing else: the token of one host cannot share
//!   another host's device to itself, since `configure` is a person's.
//! - **Use.** Every operation runs on the device's own host, over the same
//!   SSH (or local spawn) the fleet runs everything else with, so a session
//!   on host B drives a phone plugged into host A without either host
//!   reaching the other. `run` takes a closed set of `adb` / `simctl` /
//!   `devicectl` verbs, each argument quoted; `install` copies an app from
//!   the caller's host to the device's host first.
//! - **Claims.** A claim is an advisory lease ([`DEFAULT_CLAIM_SECS`]): while
//!   it holds, only its holder uses the device, and each use extends it. A
//!   person may release anyone's claim.
//! - **Queue.** `claim` with `queue` on a device someone else holds joins
//!   its line instead of failing. Whenever the device is read, a claim that
//!   is gone or lapsed passes to the first in line for [`HANDOFF_SECS`]
//!   (each use extends it as usual), so a waiter that went away holds the
//!   others up only that long. A place older than [`MAX_WAIT_SECS`] lapses.

pub mod scripts;

use crate::ipc_error::{codes, lock, IpcError};
use crate::service::view_scope::ViewScope;
use crate::ssh::SshExec;
use crate::store::{now_unix, DebugDeviceRow, DebugDeviceWaiter, SeenDevice, Store};
use scripts::{BootTarget, Bootable, RunOutput, Target};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A host whose last scan is older than this is rescanned by [`list`].
pub const STALE_SECS: i64 = 300;
/// How long a claim lasts unless the claimer says otherwise; each use by
/// its holder extends it to at least this far ahead.
pub const DEFAULT_CLAIM_SECS: i64 = 30 * 60;
/// The longest claim one call may take.
pub const MAX_CLAIM_SECS: i64 = 24 * 3600;
/// How long a claim handed to the first in line lasts unless it uses or
/// renews it.
pub const HANDOFF_SECS: i64 = 10 * 60;
/// How long a place in a device's line lasts.
pub const MAX_WAIT_SECS: i64 = 24 * 3600;
/// The largest app `install` copies between hosts.
pub const MAX_INSTALL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SCAN_WALL: Duration = Duration::from_secs(45);
const MAX_LABEL_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Android,
    Ios,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Android => "android",
            Platform::Ios => "ios",
        }
    }
}

/// One device as callers see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugDevice {
    pub id: i64,
    /// The label if a person set one, else the device's own name.
    pub title: String,
    /// The host it is attached to; every command runs there.
    pub host: String,
    /// `android` | `ios`.
    pub platform: String,
    /// `physical` | `emulator` | `simulator`.
    pub kind: String,
    /// Stable per host: an adb serial, `avd:<name>`, or a UDID.
    pub key: String,
    /// What the host's tools address it by now (absent while a stopped
    /// emulator has none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    /// `online` | `booted` (ready) · `offline` | `unauthorized` |
    /// `shutdown` | `missing` (not).
    pub state: String,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Sessions on other hosts of the same org may use it too.
    pub shared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_until: Option<i64>,
    /// Whether the live claim is the ASKER's own. Absent from a hub older
    /// than this field, which a caller must read as "not said", not as no:
    /// a desktop's mirror uses it to leave alone a claim it already held and
    /// never to release one that became another holder's (reviews w15-2,
    /// w15-3); its own client name, stored locally, can be stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by_you: Option<bool>,
    /// Who waits for the claim, first in line first: each gets it in turn
    /// when the one before releases it or lets it lapse.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue: Vec<QueuedHolder>,
    /// How many wait: `queue`'s length, for a page's count.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waiting: u32,
    /// The asker's own place in [`Self::queue`] (1: next), when it waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_place: Option<u32>,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

/// One holder waiting for a device's claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedHolder {
    /// Who waits, as a claim records it.
    pub holder: String,
    /// What the claim it gets will say it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub queued_at: i64,
}

use crate::serde_util::is_zero_u32 as is_zero;

fn is_ready(state: &str) -> bool {
    matches!(state, "online" | "booted")
}

impl DebugDevice {
    fn from_row(r: DebugDeviceRow, now: i64) -> Self {
        // An expired claim reads as no claim; the row is cleared on the
        // next claim or release.
        let live = r.claimed_until.is_some_and(|u| u > now);
        DebugDevice {
            id: r.id,
            title: r.label.clone().unwrap_or_else(|| r.name.clone()),
            host: r.host_alias,
            platform: r.platform,
            kind: r.kind,
            key: r.dev_key,
            serial: r.serial,
            name: r.name,
            model: r.model,
            os_version: r.os_version,
            ready: is_ready(&r.state),
            state: r.state,
            label: r.label,
            shared: r.shared,
            claimed_by: r.claimed_by.filter(|_| live),
            claim_note: r.claim_note.filter(|_| live),
            claimed_until: r.claimed_until.filter(|_| live),
            queue: vec![],
            waiting: 0,
            claimed_by_you: None,
            queue_place: None,
            first_seen_at: r.first_seen_at,
            last_seen_at: r.last_seen_at,
        }
    }

    /// How a script addresses it, when it can be addressed now.
    fn target(&self) -> Option<Target> {
        let serial = self.serial.clone()?;
        Some(match (self.platform.as_str(), self.kind.as_str()) {
            ("android", _) => Target::Adb { serial },
            ("ios", "simulator") => Target::Simulator { udid: serial },
            ("ios", _) => Target::IosDevice { udid: serial },
            _ => return None,
        })
    }

    /// `host/title`, for messages.
    fn display(&self) -> String {
        format!("{}/{} (#{})", self.host, self.title, self.id)
    }
}

/// When each visible host was last scanned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostScanState {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceList {
    pub devices: Vec<DebugDevice>,
    pub hosts: Vec<HostScanState>,
}

/// What one host's scan found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostScan {
    pub host: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Devices attached or running now.
    pub found: usize,
    /// The host's tools fleet found (`adb`, `emulator`, `xcrun`).
    pub tools: Vec<String>,
    /// Emulators and simulators `boot` could start.
    pub bootable: Vec<Bootable>,
}

/// Who is asking, as far as devices go.
#[derive(Debug, Clone)]
pub struct Asker {
    pub scope: ViewScope,
    /// What a claim records as its holder: `host:<alias>` (with `#<session>`
    /// when the request proves its pane), `client:<name>` or `master`.
    pub holder: String,
}

impl Asker {
    /// A host's own Claude rather than a person.
    pub fn is_host(&self) -> bool {
        self.scope.host.is_some()
    }

    /// The desktop on its own store: every device, as a person.
    pub fn desktop() -> Self {
        Asker {
            scope: ViewScope::internal(),
            holder: "you (desktop)".into(),
        }
    }
}

/// The hosts `asker` may see devices on, with each host's org.
fn visible_hosts(s: &Store, asker: &Asker) -> Result<BTreeMap<String, Option<i64>>, IpcError> {
    let mut out = BTreeMap::new();
    for h in s.list_hosts()? {
        if h.hidden {
            continue;
        }
        let shown = match asker.scope.host.as_deref() {
            // A host token: its own host, and hosts of its own org (whose
            // SHARED devices it may use — `may_use` narrows to those).
            Some(own) => h.alias == own || h.org_id == s.host_org(own)?,
            // A person: the hosts its org scope sees.
            None => asker.scope.org.sees_org(h.org_id),
        };
        if shown {
            out.insert(h.alias, h.org_id);
        }
    }
    Ok(out)
}

fn may_use(asker: &Asker, d: &DebugDevice) -> bool {
    match asker.scope.host.as_deref() {
        Some(own) => d.host == own || d.shared,
        None => true,
    }
}

/// Pass every gone or lapsed claim to the first in its device's line.
fn settle_queue(s: &Store, now: i64) -> Result<(), IpcError> {
    s.debug_devices_settle_queue(now, now - MAX_WAIT_SECS, HANDOFF_SECS)?;
    Ok(())
}

/// Every device `asker` may see, read from the store (no scan), each with
/// its line.
pub fn visible(s: &Store, asker: &Asker) -> Result<Vec<DebugDevice>, IpcError> {
    let hosts = visible_hosts(s, asker)?;
    let now = now_unix();
    settle_queue(s, now)?;
    let mut lines: BTreeMap<i64, Vec<DebugDeviceWaiter>> = BTreeMap::new();
    for w in s.debug_device_queue()? {
        lines.entry(w.device_id).or_default().push(w);
    }
    Ok(s.debug_devices()?
        .into_iter()
        .filter(|r| hosts.contains_key(&r.host_alias))
        .map(|r| {
            let mut d = DebugDevice::from_row(r, now);
            let line = lines.remove(&d.id).unwrap_or_default();
            d.claimed_by_you = Some(d.claimed_by.as_deref() == Some(asker.holder.as_str()));
            d.queue_place = line
                .iter()
                .position(|w| w.holder == asker.holder)
                .map(|i| i as u32 + 1);
            d.waiting = line.len() as u32;
            d.queue = line
                .into_iter()
                .map(|w| QueuedHolder {
                    holder: w.holder,
                    note: w.note,
                    queued_at: w.queued_at,
                })
                .collect();
            d
        })
        .filter(|d| may_use(asker, d))
        .collect())
}

/// Hosts a scan for `asker` covers: a host token scans its own host only.
fn scannable_hosts(s: &Store, asker: &Asker, only: Option<&str>) -> Result<Vec<String>, IpcError> {
    let hosts: Vec<String> = match asker.scope.host.as_deref() {
        Some(own) => vec![own.to_string()],
        None => visible_hosts(s, asker)?.into_keys().collect(),
    };
    let hosts: Vec<String> = hosts
        .into_iter()
        .filter(|h| crate::service::hub::ensure_local_allowed(h).is_ok())
        .collect();
    match only {
        Some(one) if hosts.iter().any(|h| h == one) => Ok(vec![one.to_string()]),
        Some(one) => Err(IpcError::new(
            codes::E_NOTFOUND,
            format!("host {one} not found"),
        )),
        None => Ok(hosts),
    }
}

fn script_error(host: &str, what: &str, out: &std::process::Output) -> IpcError {
    let why = scripts::failure(&out.stderr).unwrap_or_else(|| {
        let e = String::from_utf8_lossy(&out.stderr);
        let e = e.trim();
        if e.is_empty() {
            format!("exit status {:?}", out.status.code())
        } else {
            e.chars().take(300).collect()
        }
    });
    IpcError::new(codes::E_SHELL, format!("{host}: {what}: {why}"))
}

/// Scan one host and record the result. A bootable device fleet already
/// inventoried (an AVD or simulator that ran before) is kept as
/// `shutdown` rather than turning `missing`.
pub async fn scan_host(store: &Mutex<Store>, ssh: &dyn SshExec, host: &str) -> HostScan {
    let res = crate::ssh::run_shell_bounded(
        ssh,
        host,
        &scripts::scan_script(),
        CONNECT_TIMEOUT,
        SCAN_WALL,
    )
    .await
    .and_then(|out| {
        if out.status.success() {
            scripts::parse_scan(&out.stdout)
        } else {
            Err(script_error(host, "device scan", &out))
        }
    });
    let now = now_unix();
    let fail = |e: &IpcError| HostScan {
        host: host.to_string(),
        ok: false,
        error: Some(e.message.clone()),
        found: 0,
        tools: vec![],
        bootable: vec![],
    };
    let scan = match res {
        Ok(scan) => scan,
        Err(e) => {
            if let Ok(s) = lock(store) {
                let _ = s.debug_devices_scan_failed(host, &e.message, now);
            }
            return fail(&e);
        }
    };
    let recorded = (|| -> Result<(), IpcError> {
        let s = lock(store)?;
        let known: BTreeSet<String> = s
            .debug_devices()?
            .into_iter()
            .filter(|r| r.host_alias == host)
            .map(|r| r.dev_key)
            .collect();
        let mut seen: Vec<SeenDevice> = scan.running.clone();
        for b in scan.bootable.iter().filter(|b| known.contains(&b.key)) {
            seen.push(SeenDevice {
                dev_key: b.key.clone(),
                platform: b.platform.clone(),
                kind: b.kind.clone(),
                serial: b.udid.clone(),
                name: b.name.clone(),
                model: None,
                os_version: b.os_version.clone(),
                state: "shutdown".into(),
            });
        }
        s.debug_devices_apply_scan(host, &seen, now)?;
        Ok(())
    })();
    match recorded {
        Ok(()) => HostScan {
            host: host.to_string(),
            ok: true,
            error: None,
            found: scan.running.len(),
            tools: scan.tools,
            bootable: scan.bootable,
        },
        Err(e) => fail(&e),
    }
}

/// Scan `hosts` concurrently.
pub async fn scan_hosts(
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    hosts: &[String],
) -> Vec<HostScan> {
    futures_util::future::join_all(hosts.iter().map(|h| scan_host(store, ssh, h))).await
}

/// Scan the hosts `asker` may scan (`only` one of them, if given).
pub async fn scan(
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    asker: &Asker,
    only: Option<&str>,
) -> Result<Vec<HostScan>, IpcError> {
    let hosts = {
        let s = lock(store)?;
        scannable_hosts(&s, asker, only)?
    };
    Ok(scan_hosts(store, ssh, &hosts).await)
}

/// Hosts whose background rescan is running, so a burst of lists starts
/// one per host.
fn in_flight() -> &'static Mutex<BTreeSet<String>> {
    static IN_FLIGHT: std::sync::OnceLock<Mutex<BTreeSet<String>>> = std::sync::OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

/// Rescan, in the background, every host in `hosts` whose last scan is
/// older than [`STALE_SECS`] (or that was never scanned).
pub fn refresh_stale_in_background(
    store: Arc<Mutex<Store>>,
    ssh: Arc<dyn SshExec>,
    hosts: Vec<String>,
) {
    let stale: Vec<String> = {
        let Ok(s) = lock(&store) else { return };
        let Ok(scans) = s.debug_device_scans() else {
            return;
        };
        let now = now_unix();
        let mut busy = in_flight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        hosts
            .into_iter()
            .filter(|h| {
                scans
                    .get(h)
                    .is_none_or(|sc| now - sc.scanned_at >= STALE_SECS)
            })
            .filter(|h| busy.insert(h.clone()))
            .collect()
    };
    if stale.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let _ = scan_hosts(&store, &*ssh, &stale).await;
        let mut busy = in_flight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for h in &stale {
            busy.remove(h);
        }
    });
}

/// The devices `asker` sees, with each visible host's last scan. With
/// `refresh`, scan first and wait; otherwise answer the stored rows and
/// rescan stale hosts in the background.
pub async fn list(
    store: &Arc<Mutex<Store>>,
    ssh: Arc<dyn SshExec>,
    asker: &Asker,
    refresh: bool,
) -> Result<DeviceList, IpcError> {
    let hosts = {
        let s = lock(store)?;
        scannable_hosts(&s, asker, None)?
    };
    if refresh {
        scan_hosts(store, &*ssh, &hosts).await;
    } else {
        refresh_stale_in_background(store.clone(), ssh, hosts);
    }
    let s = lock(store)?;
    let devices = visible(&s, asker)?;
    let scans = s.debug_device_scans()?;
    let hosts = visible_hosts(&s, asker)?
        .into_keys()
        .filter(|h| {
            asker.scope.host.is_none()
                || devices.iter().any(|d| &d.host == h)
                || asker.scope.host.as_deref() == Some(h)
        })
        .map(|h| {
            let sc = scans.get(&h);
            HostScanState {
                scanned_at: sc.map(|x| x.scanned_at),
                error: sc.and_then(|x| x.error.clone()),
                host: h,
            }
        })
        .collect();
    Ok(DeviceList { devices, hosts })
}

/// Find one device among those `asker` may use: by id, or by a label,
/// name, serial or key (case-insensitive), optionally as `host/that`.
pub fn resolve(s: &Store, asker: &Asker, reference: &str) -> Result<DebugDevice, IpcError> {
    let all = visible(s, asker)?;
    let r = reference.trim();
    // `#12` is an id and only that; a bare `12` is an id unless it is also
    // another device's serial or name, which is then ambiguous.
    let by_id = r
        .trim_start_matches('#')
        .parse::<i64>()
        .ok()
        .and_then(|id| all.iter().find(|d| d.id == id));
    if let Some(d) = by_id.filter(|_| r.starts_with('#')) {
        return Ok(d.clone());
    }
    let (host, what) = match r.split_once('/') {
        Some((h, w)) if all.iter().any(|d| d.host == h) => (Some(h), w),
        _ => (None, r),
    };
    let eq = |a: &str| a.eq_ignore_ascii_case(what);
    let hits: Vec<&DebugDevice> = all
        .iter()
        .filter(|d| host.is_none_or(|h| d.host == h))
        .filter(|d| {
            d.label.as_deref().is_some_and(eq)
                || eq(&d.name)
                || d.serial.as_deref().is_some_and(eq)
                || eq(&d.key)
        })
        .collect();
    if let Some(d) = by_id {
        if hits.iter().all(|h| h.id == d.id) {
            return Ok(d.clone());
        }
        return Err(IpcError::new(
            codes::E_AMBIGUOUS,
            format!(
                "{r:?} is the id of {} and names {}; say #{} for the id",
                d.display(),
                hits.iter()
                    .map(|h| h.display())
                    .collect::<Vec<_>>()
                    .join(", "),
                d.id
            ),
        ));
    }
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(IpcError::new(
            codes::E_NOTFOUND,
            format!("no debug device {r:?}; list shows the ones you can use"),
        )),
        many => Err(IpcError::new(
            codes::E_AMBIGUOUS,
            format!(
                "{r:?} matches {}; name one by id",
                many.iter()
                    .map(|d| d.display())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// Refuse when someone else holds a live claim; extend the holder's own.
fn check_claim(s: &Store, asker: &Asker, d: &DebugDevice) -> Result<(), IpcError> {
    match d.claimed_by.as_deref() {
        Some(h) if h != asker.holder => Err(IpcError::new(
            codes::E_CONFLICT,
            format!(
                "{} is claimed by {h}{} for {} more min{}; claim it with queue to wait in \
                 line, or ask a person to release it",
                d.display(),
                d.claim_note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default(),
                (d.claimed_until.unwrap_or(0) - now_unix()).max(0) / 60 + 1,
                waiting(d),
            ),
        )),
        Some(_) => {
            s.debug_device_extend_claim(d.id, &asker.holder, now_unix() + DEFAULT_CLAIM_SECS)?;
            Ok(())
        }
        None => Ok(()),
    }
}

/// The device, usable by `asker` now: visible, not claimed by another, and
/// ready (unless `any_state`).
fn usable(
    store: &Mutex<Store>,
    asker: &Asker,
    reference: &str,
    any_state: bool,
) -> Result<DebugDevice, IpcError> {
    usable_as(store, asker, reference, any_state, false)
}

/// [`usable`] for a read that changes nothing on the device (a screenshot,
/// its logs): a person may look at a device another holds, so the device
/// strip and the chat's cards can show what a session is testing on; the
/// claim is neither checked nor extended. A host's session still needs the
/// claim, as for any use.
fn readable(store: &Mutex<Store>, asker: &Asker, reference: &str) -> Result<DebugDevice, IpcError> {
    usable_as(store, asker, reference, false, !asker.is_host())
}

fn usable_as(
    store: &Mutex<Store>,
    asker: &Asker,
    reference: &str,
    any_state: bool,
    skip_claim: bool,
) -> Result<DebugDevice, IpcError> {
    let s = lock(store)?;
    let d = resolve(&s, asker, reference)?;
    if !skip_claim {
        check_claim(&s, asker, &d)?;
    }
    if !any_state && !d.ready {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "{} is {}{}",
                d.display(),
                d.state,
                match d.state.as_str() {
                    "unauthorized" => ": accept the USB debugging prompt on the phone, then scan",
                    "shutdown" => ": boot it first",
                    "missing" =>
                        ": it was not seen on the last scan; plug it in or start it, then scan",
                    _ => "",
                }
            ),
        ));
    }
    Ok(d)
}

fn target_of(d: &DebugDevice) -> Result<Target, IpcError> {
    d.target().ok_or_else(|| {
        IpcError::new(
            codes::E_INVALID_STATE,
            format!("{} has no address now; boot it first", d.display()),
        )
    })
}

/// `, N waiting` when others wait for `d`, for messages.
fn waiting(d: &DebugDevice) -> String {
    match d.queue.len() {
        0 => String::new(),
        n => format!(", {n} waiting"),
    }
}

/// Claim a device for `secs` (default [`DEFAULT_CLAIM_SECS`]). When someone
/// else holds it: with `queue`, join (or keep) a place in its line and
/// answer the device with that place in `queue_place`; without, refuse.
pub fn claim(
    store: &Mutex<Store>,
    asker: &Asker,
    reference: &str,
    secs: Option<i64>,
    note: Option<&str>,
    queue: bool,
) -> Result<DebugDevice, IpcError> {
    let s = lock(store)?;
    let d = resolve(&s, asker, reference)?;
    let note = note
        .map(|n| n.trim().chars().take(200).collect::<String>())
        .filter(|n| !n.is_empty());
    // Resolving moved the line along, so a free device has nobody waiting
    // ahead of the asker: anyone who was is its holder now.
    if let Some(h) = d.claimed_by.as_deref().filter(|h| *h != asker.holder) {
        if !queue {
            return Err(IpcError::new(
                codes::E_CONFLICT,
                format!(
                    "{} is already claimed by {h}{}; claim it with queue to wait in line",
                    d.display(),
                    waiting(&d)
                ),
            ));
        }
        s.debug_device_enqueue(d.id, &asker.holder, note.as_deref(), now_unix())?;
        return reread(&s, asker, d.id);
    }
    let secs = secs.unwrap_or(DEFAULT_CLAIM_SECS).clamp(60, MAX_CLAIM_SECS);
    s.debug_device_claim(d.id, &asker.holder, note.as_deref(), now_unix() + secs)?;
    s.debug_device_dequeue(d.id, &asker.holder)?;
    reread(&s, asker, d.id)
}

/// Release a claim: the holder's own, or any one by a person; the next in
/// line, if any, gets it. A caller waiting in the line of a device someone
/// else holds only leaves the line, so leaving never takes the claim from
/// its holder; a holder that releases also leaves.
pub fn release(
    store: &Mutex<Store>,
    asker: &Asker,
    reference: &str,
) -> Result<DebugDevice, IpcError> {
    let s = lock(store)?;
    let d = resolve(&s, asker, reference)?;
    match d.claimed_by.as_deref() {
        Some(h) if h != asker.holder && d.queue_place.is_some() => {}
        Some(h) if h != asker.holder && asker.is_host() => {
            return Err(IpcError::new(
                codes::E_FORBIDDEN,
                format!(
                    "{} is claimed by {h}; only its holder or a person releases it",
                    d.display()
                ),
            ));
        }
        _ => {
            s.debug_device_release(d.id)?;
        }
    }
    s.debug_device_dequeue(d.id, &asker.holder)?;
    reread(&s, asker, d.id)
}

/// The device as `asker` sees it now, its line moved along.
fn reread(s: &Store, asker: &Asker, id: i64) -> Result<DebugDevice, IpcError> {
    visible(s, asker)?
        .into_iter()
        .find(|d| d.id == id)
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("debug device #{id} not found")))
}

fn person_only(asker: &Asker, what: &str) -> Result<(), IpcError> {
    if asker.is_host() {
        return Err(IpcError::new(
            codes::E_FORBIDDEN,
            format!("{what} is a person's: set it in Debug devices on the desktop"),
        ));
    }
    Ok(())
}

/// A person's settings for a device: its label (empty clears it) and
/// whether other hosts' sessions may use it.
pub fn configure(
    store: &Mutex<Store>,
    asker: &Asker,
    id: i64,
    label: Option<&str>,
    shared: Option<bool>,
) -> Result<DebugDevice, IpcError> {
    person_only(asker, "a device's label and sharing")?;
    let s = lock(store)?;
    let d = resolve(&s, asker, &format!("#{id}"))?;
    let label = label.map(|l| {
        let l = l.trim();
        if l.is_empty() {
            None
        } else {
            Some(l)
        }
    });
    if let Some(Some(l)) = label {
        if l.chars().count() > MAX_LABEL_CHARS || l.contains('/') {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!("a label is at most {MAX_LABEL_CHARS} characters, with no '/'"),
            ));
        }
    }
    s.debug_device_configure(d.id, label, shared)?;
    reread(&s, asker, d.id)
}

/// Drop a device from the inventory. A device still attached comes back
/// on the next scan, without its label or sharing.
pub fn forget(store: &Mutex<Store>, asker: &Asker, id: i64) -> Result<bool, IpcError> {
    person_only(asker, "forgetting a device")?;
    let s = lock(store)?;
    let d = resolve(&s, asker, &format!("#{id}"))?;
    Ok(s.debug_device_forget(d.id)? > 0)
}

async fn run_on(
    ssh: &dyn SshExec,
    host: &str,
    what: &str,
    script: &str,
    wall: Duration,
) -> Result<std::process::Output, IpcError> {
    let out = crate::ssh::run_shell_bounded(ssh, host, script, CONNECT_TIMEOUT, wall).await?;
    if !out.status.success() {
        return Err(script_error(host, what, &out));
    }
    Ok(out)
}

/// The app's file name as the source host's pack step printed it (review
/// w09-2). It becomes a path on the DEVICE's host, so it must be one plain
/// component: the source host controls its own shell and could print
/// `../../other.apk` to install (and probe for) any file there.
fn checked_app_name(source_host: &str, name: &str) -> Result<String, IpcError> {
    let name = name.trim();
    crate::validate::path_component("app name", name)
        .and_then(|()| {
            if name.starts_with('.') {
                Err(IpcError::new(
                    codes::E_VALIDATE,
                    "app name must not start with '.'",
                ))
            } else {
                Ok(())
            }
        })
        .map_err(|e| {
            IpcError::new(
                codes::E_PARSE,
                format!(
                    "{source_host}: pack printed an unusable app name: {}",
                    e.message
                ),
            )
        })?;
    Ok(name.to_string())
}

/// The longest `run` may take, and its default.
pub const MAX_RUN_SECS: u64 = 600;
pub const DEFAULT_RUN_SECS: u64 = 60;

/// Run one `adb` / `simctl` / `devicectl` command against a device.
pub async fn run(
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    asker: &Asker,
    reference: &str,
    args: &[String],
    timeout_secs: Option<u64>,
) -> Result<RunOutput, IpcError> {
    let d = usable(store, asker, reference, false)?;
    let target = target_of(&d)?;
    scripts::check_run_args(&target, args)?;
    // `adb reverse` lets the device connect to its HOST's loopback. A host's
    // session may do that to its own host; on a device another host shares
    // it would reach across the per-host boundary.
    if let Some(own) = asker.scope.host.as_deref() {
        if d.host != own && scripts::opens_host_port(&target, args) {
            return Err(IpcError::new(
                codes::E_FORBIDDEN,
                format!(
                    "adb reverse opens a port of {} (the device's host) to the device; a \
                     session on another host may not. Ask a person, or a session on {}",
                    d.host, d.host
                ),
            ));
        }
    }
    let wall = Duration::from_secs(
        timeout_secs
            .unwrap_or(DEFAULT_RUN_SECS)
            .clamp(1, MAX_RUN_SECS),
    );
    let out = run_on(
        ssh,
        &d.host,
        "run",
        &scripts::run_script(&target, args),
        wall,
    )
    .await?;
    scripts::parse_run(&out.stdout)
}

/// Recent log lines from a device (see [`scripts::logs_script`]).
#[allow(clippy::too_many_arguments)]
pub async fn logs(
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    asker: &Asker,
    reference: &str,
    lines: Option<u32>,
    since_secs: Option<u32>,
    filter: Option<&str>,
    contains: Option<&str>,
) -> Result<RunOutput, IpcError> {
    let d = readable(store, asker, reference)?;
    let target = target_of(&d)?;
    let script = scripts::logs_script(
        &target,
        lines.unwrap_or(200),
        since_secs.unwrap_or(300),
        filter,
        contains,
    )?;
    let out = run_on(ssh, &d.host, "logs", &script, Duration::from_secs(120)).await?;
    scripts::parse_run(&out.stdout)
}

/// A screenshot: the image bytes and their MIME type.
pub async fn screenshot(
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    asker: &Asker,
    reference: &str,
) -> Result<(DebugDevice, Vec<u8>, &'static str), IpcError> {
    let d = readable(store, asker, reference)?;
    let target = target_of(&d)?;
    let out = run_on(
        ssh,
        &d.host,
        "screenshot",
        &scripts::screenshot_script(&target),
        Duration::from_secs(60),
    )
    .await?;
    let (bytes, mime) = scripts::parse_screenshot(&out.stdout)?;
    Ok((d, bytes, mime))
}

/// Start `host`'s adb server; the device mirror's preflight calls this when
/// the server does not answer.
pub async fn start_adb_server(ssh: &dyn SshExec, host: &str) -> Result<(), IpcError> {
    run_on(
        ssh,
        host,
        "adb start-server",
        &scripts::start_server_script(),
        Duration::from_secs(30),
    )
    .await
    .map(|_| ())
}

/// Start an emulator or simulator: an inventoried device by reference, or
/// a bootable one by `host` and its name, AVD name or UDID (from a scan).
pub async fn boot(
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    asker: &Asker,
    reference: Option<&str>,
    host: Option<&str>,
    name: Option<&str>,
) -> Result<String, IpcError> {
    let (host, target, id) = match (reference, host, name) {
        (Some(r), _, _) => {
            let d = usable(store, asker, r, true)?;
            let t = if let Some(avd) = d.key.strip_prefix("avd:") {
                BootTarget::Avd {
                    name: avd.to_string(),
                }
            } else if d.kind == "simulator" {
                BootTarget::Simulator {
                    udid: d.key.clone(),
                }
            } else {
                return Err(IpcError::new(
                    codes::E_UNSUPPORTED,
                    format!(
                        "{} is a {} device; only emulators and simulators boot",
                        d.display(),
                        d.platform
                    ),
                ));
            };
            (d.host.clone(), t, Some(d.id))
        }
        (None, Some(h), Some(n)) => {
            if asker.is_host() && asker.scope.host.as_deref() != Some(h) {
                return Err(IpcError::new(
                    codes::E_FORBIDDEN,
                    "a host's session boots a device that is not inventoried yet only on its own host".to_string(),
                ));
            }
            let scans = scan(store, ssh, asker, Some(h)).await?;
            let found = scans.into_iter().next().filter(|s| s.ok).ok_or_else(|| {
                IpcError::new(
                    codes::E_SHELL,
                    format!("{h}: could not scan for bootable devices"),
                )
            })?;
            let b = found
                .bootable
                .iter()
                .find(|b| {
                    b.name.eq_ignore_ascii_case(n)
                        || b.key.eq_ignore_ascii_case(n)
                        || b.key
                            .strip_prefix("avd:")
                            .is_some_and(|k| k.eq_ignore_ascii_case(n))
                })
                .ok_or_else(|| {
                    IpcError::new(
                        codes::E_NOTFOUND,
                        format!(
                            "{h} has no stopped emulator or simulator {n:?}; bootable: {}",
                            found
                                .bootable
                                .iter()
                                .map(|b| b.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                })?;
            let t = match &b.udid {
                Some(u) => BootTarget::Simulator { udid: u.clone() },
                None => BootTarget::Avd {
                    name: b.key.trim_start_matches("avd:").to_string(),
                },
            };
            // The emulator may be inventoried already, and claimed: a boot
            // by name answers to the claim as a boot by device does, and
            // moves the row's state (review w15-6).
            let known = {
                let s = lock(store)?;
                visible(&s, asker)?
                    .into_iter()
                    .find(|d| d.host == h && d.key == b.key)
                    .map(|d| d.id)
            };
            let id = match known {
                Some(id) => Some(usable(store, asker, &format!("#{id}"), true)?.id),
                None => None,
            };
            (h.to_string(), t, id)
        }
        _ => {
            return Err(IpcError::new(
                codes::E_INVALID,
                "boot needs device, or host and name".to_string(),
            ))
        }
    };
    let out = run_on(
        ssh,
        &host,
        "boot",
        &scripts::boot_script(&target),
        Duration::from_secs(120),
    )
    .await?;
    let said = scripts::first_line(&out.stdout).unwrap_or_default();
    if matches!(target, BootTarget::Simulator { .. }) {
        // The simulator is up: inventory it now, so the next call finds it.
        let _ = scan_host(store, ssh, &host).await;
    } else if let Some(id) = id {
        let s = lock(store)?;
        s.debug_device_set_state(id, "booting")?;
    }
    Ok(said)
}

/// Stop a running emulator or simulator.
pub async fn shutdown(
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    asker: &Asker,
    reference: &str,
) -> Result<DebugDevice, IpcError> {
    let d = usable(store, asker, reference, false)?;
    let script = scripts::shutdown_script(&target_of(&d)?)?;
    run_on(ssh, &d.host, "shutdown", &script, Duration::from_secs(60)).await?;
    let s = lock(store)?;
    s.debug_device_set_state(d.id, "shutdown")?;
    reread(&s, asker, d.id)
}

/// Where an app to install is: a path on `from_host`.
pub struct InstallFrom<'a> {
    pub host: &'a str,
    pub path: &'a str,
}

/// Install an app on a device. When the app is on another host than the
/// device, it is packed there, copied through this machine in
/// [`scripts::RUN_OUTPUT_BYTES`]-independent chunks, and unpacked on the
/// device's host first; both staging folders are removed afterwards.
pub async fn install(
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    asker: &Asker,
    reference: &str,
    from: InstallFrom<'_>,
    downgrade: bool,
) -> Result<RunOutput, IpcError> {
    let d = usable(store, asker, reference, false)?;
    let target = target_of(&d)?;
    if from.path.trim().is_empty() || from.path.contains('\0') {
        return Err(IpcError::new(
            codes::E_INVALID,
            "install needs a path".to_string(),
        ));
    }
    if asker.is_host() && asker.scope.host.as_deref() != Some(from.host) {
        return Err(IpcError::new(
            codes::E_FORBIDDEN,
            "a host's session installs an app from its own host".to_string(),
        ));
    }
    {
        let s = lock(store)?;
        if !visible_hosts(&s, asker)?.contains_key(from.host)
            && asker.scope.host.as_deref() != Some(from.host)
        {
            return Err(IpcError::new(
                codes::E_NOTFOUND,
                format!("host {} not found", from.host),
            ));
        }
    }
    let wall = Duration::from_secs(MAX_RUN_SECS);
    if from.host == d.host {
        let out = run_on(
            ssh,
            &d.host,
            "install",
            &scripts::install_script(&target, from.path, downgrade),
            wall,
        )
        .await?;
        return scripts::parse_run(&out.stdout);
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let src = stage(ssh, from.host, &format!("{id}-src")).await?;
    let result = async {
        let dst = stage(ssh, &d.host, &format!("{id}-dst")).await?;
        let copied = async {
            let packed = run_on(
                ssh,
                from.host,
                "pack",
                &scripts::pack_script(from.path, &src),
                wall,
            )
            .await?;
            let body =
                crate::service::move_session::carry::payload(&packed.stdout).unwrap_or_default();
            let text = String::from_utf8_lossy(body);
            let mut lines = text.lines();
            let size: u64 = lines
                .next()
                .and_then(|l| l.trim().parse().ok())
                .ok_or_else(|| {
                    IpcError::new(
                        codes::E_PARSE,
                        format!("{}: pack printed no size", from.host),
                    )
                })?;
            let name = checked_app_name(from.host, lines.next().unwrap_or(""))?;
            if size > MAX_INSTALL_BYTES {
                return Err(IpcError::new(
                    codes::E_LIMIT,
                    format!("the app is over {} MiB packed", MAX_INSTALL_BYTES >> 20),
                ));
            }
            let archive = format!("{src}/app.tgz");
            let chunk = crate::service::move_session::carry::CHUNK_BYTES;
            let mut got = 0u64;
            while got < size {
                let want = chunk.min(size - got);
                let out = crate::ssh::run_shell_bounded(
                    ssh,
                    from.host,
                    &crate::service::move_session::carry::chunk_script(&archive, got, want),
                    CONNECT_TIMEOUT,
                    wall,
                )
                .await?;
                let bytes = crate::service::move_session::carry::payload(&out.stdout)
                    .filter(|b| b.len() as u64 == want)
                    .ok_or_else(|| {
                        IpcError::new(codes::E_IO, format!("{}: short read of the app", from.host))
                    })?
                    .to_vec();
                let quoted = crate::shell::quote(&scripts::append_script(&dst));
                let out = ssh
                    .run_with_stdin(
                        &d.host,
                        &["bash", "-lc", &quoted],
                        bytes,
                        CONNECT_TIMEOUT,
                        wall,
                        4096,
                    )
                    .await?;
                if !out.status.success() {
                    return Err(script_error(&d.host, "copy", &out));
                }
                got += want;
            }
            let out = run_on(
                ssh,
                &d.host,
                "unpack",
                &scripts::unpack_script(&dst, &name),
                wall,
            )
            .await?;
            scripts::first_line(&out.stdout).ok_or_else(|| {
                IpcError::new(
                    codes::E_PARSE,
                    format!("{}: unpack printed no path", d.host),
                )
            })
        }
        .await;
        let res = match copied {
            Ok(path) => run_on(
                ssh,
                &d.host,
                "install",
                &scripts::install_script(&target, &path, downgrade),
                wall,
            )
            .await
            .and_then(|out| scripts::parse_run(&out.stdout)),
            Err(e) => Err(e),
        };
        let _ = crate::ssh::run_shell(
            ssh,
            &d.host,
            &scripts::cleanup_script(&dst),
            CONNECT_TIMEOUT,
        )
        .await;
        res
    }
    .await;
    let _ = crate::ssh::run_shell(
        ssh,
        from.host,
        &scripts::cleanup_script(&src),
        CONNECT_TIMEOUT,
    )
    .await;
    result
}

async fn stage(ssh: &dyn SshExec, host: &str, id: &str) -> Result<String, IpcError> {
    let out = run_on(
        ssh,
        host,
        "staging folder",
        &scripts::stage_dir_script(id),
        Duration::from_secs(30),
    )
    .await?;
    scripts::first_line(&out.stdout)
        .ok_or_else(|| IpcError::new(codes::E_PARSE, format!("{host}: no staging folder")))
}

#[cfg(test)]
mod tests;
