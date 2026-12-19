//! Persistent SmartLink transport/session runtime framework.
//!
//! Manages UCI configuration, interface identity lookup, UDP 38000 discovery
//! replies, concurrent TCP 38445 mutual-TLS sessions, `0x10008`/`0x10003` identity
//! & address setup, `0x10002` heartbeat timeouts, and O5 FDB topology binding
//! (`optical_sn <-> peer_mac`). Credential paths must be supplied externally;
//! no private keys or passwords are embedded or generated silently.

use super::{
    crc32,
    framing::{Address, Frame, FrameReader},
    hg_discovery_response, parse_discovery_frame,
    session::{
        is_wifi_action_response, parse_address_notify, AddressSession, Event, SmartLinkRpc,
        AP_WIFI_SERVICE_ID, HEARTBEAT_NOTIFY, HG_SERVICE_ID,
    },
    tls::build_server_config,
    DiscoveryPeer, DISCOVERY_PORT, DISCOVERY_REQUEST, VERIFIED_DISCOVERY_CAPABILITY,
    VERIFIED_TLS_PORT,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    RootCertStore, ServerConnection, Stream,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const RPC_CALL_TIMEOUT: Duration = Duration::from_secs(12);
const TOPOLOGY_FRESHNESS_SECS: u64 = 60;
const HEARTBEAT_TIMEOUT_SECS: u64 = 90;
const DISCOVERY_PEER_TTL: Duration = Duration::from_secs(60);
const MAX_DISCOVERY_PEERS: usize = 64;
const MAX_CONCURRENT_SESSIONS: usize = 16;
const SETUP_DEADLINE: Duration = Duration::from_secs(15);

/// Persistent SmartLink server configuration loaded from external UCI / host state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartLinkServiceConfig {
    pub enabled: bool,
    pub interface: String,
    pub local_ip: Option<Ipv4Addr>,
    pub local_mac: Option<[u8; 6]>,
    pub port: u16,
    pub capability: u32,
    pub cert_der_path: String,
    pub ca_der_path: String,
    pub key_pkcs8_der_path: String,
    pub allow_expired_certs: bool,
}

impl Default for SmartLinkServiceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interface: "br-lan".into(),
            local_ip: None,
            local_mac: None,
            port: VERIFIED_TLS_PORT,
            capability: VERIFIED_DISCOVERY_CAPABILITY,
            cert_der_path: String::new(),
            ca_der_path: String::new(),
            key_pkcs8_der_path: String::new(),
            allow_expired_certs: false,
        }
    }
}

impl From<&crate::provisioning::model::SmartLinkConfig> for SmartLinkServiceConfig {
    fn from(cfg: &crate::provisioning::model::SmartLinkConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            interface: cfg.interface.clone(),
            local_ip: cfg.local_ip,
            local_mac: cfg.local_mac,
            port: VERIFIED_TLS_PORT,
            capability: VERIFIED_DISCOVERY_CAPABILITY,
            cert_der_path: cfg.cert_der_path.clone(),
            ca_der_path: cfg.ca_der_path.clone(),
            key_pkcs8_der_path: cfg.key_pkcs8_der_path.clone(),
            allow_expired_certs: cfg.allow_expired_certs,
        }
    }
}

impl SmartLinkServiceConfig {
    /// Fail closed on missing credential paths or unverified channel settings.
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if !crate::net_util::is_valid_iface_name(&self.interface) {
            return Err("smartlink requires a valid network interface name".into());
        }
        if let Some(ip) = self.local_ip {
            if !crate::net_util::is_unicast_ipv4(ip) {
                return Err("smartlink local_ip must be a valid unicast IPv4 address".into());
            }
        }
        if let Some(mac) = self.local_mac {
            if !crate::net_util::is_unicast_mac(mac) {
                return Err("smartlink local_mac must be a valid unicast MAC address".into());
            }
        }
        if self.port != VERIFIED_TLS_PORT || self.capability != VERIFIED_DISCOVERY_CAPABILITY {
            return Err(format!(
                "only verified port {} / capability 0x{:x} is supported for persistent service",
                VERIFIED_TLS_PORT, VERIFIED_DISCOVERY_CAPABILITY
            ));
        }
        for (name, path) in [
            ("cert", &self.cert_der_path),
            ("ca", &self.ca_der_path),
            ("key", &self.key_pkcs8_der_path),
        ] {
            if !crate::net_util::is_valid_abs_path(path) {
                return Err(format!(
                    "smartlink {name} credential path is missing or invalid"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Offline,
    Connecting,
    Online,
    Reconnecting,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Connecting => "connecting",
            Self::Online => "online",
            Self::Reconnecting => "reconnecting",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub key: String,
    pub state: SessionState,
    pub generation: u64,
    pub last_heartbeat_at: u64,
    pub peer_device_id: u32,
    pub hg_device_id: u32,
}

pub(crate) struct RpcRequest {
    pub(crate) frame: Frame,
    pub(crate) action: String,
    pub(crate) reply: SyncSender<io::Result<Frame>>,
}

struct PeerRecord {
    state: SessionState,
    generation: u64,
    last_heartbeat_at: u64,
    peer_device_id: u32,
    hg_device_id: u32,
    rpc_tx: Option<SyncSender<RpcRequest>>,
}

#[derive(Clone, Default)]
struct TopologySnapshot {
    updated_at: Option<u64>,
    online_onus: BTreeSet<String>,
    links: BTreeMap<String, String>,
    error: Option<String>,
}

/// Thread-safe registry mapping peer MAC keys (`format_mac_key`, 12-hex uppercase)
/// to active SmartLink sessions, correlated to `optical_sn` via fresh O5 FDB topology.
#[derive(Clone, Default)]
pub struct SmartLinkRegistry {
    peers: Arc<Mutex<BTreeMap<String, PeerRecord>>>,
    topology: Arc<Mutex<TopologySnapshot>>,
    next_generation: Arc<Mutex<u64>>,
}

impl SmartLinkRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update_topology(
        &self,
        online_onus: BTreeSet<String>,
        links: Result<BTreeMap<String, String>, String>,
        now: u64,
    ) {
        let mut topo = self.topology.lock().unwrap();
        topo.updated_at = Some(now);
        topo.online_onus = online_onus;
        match links {
            Ok(map) => {
                topo.links = map;
                topo.error = None;
            }
            Err(err) => {
                topo.links.clear();
                topo.error = Some(err);
            }
        }
    }

    /// Bind or refresh an active peer session using an established `0x10008` MAC/CRC32
    /// identity after `0x10003` address exchange completed.
    pub(crate) fn register_online(
        &self,
        mac_key: impl Into<String>,
        peer_mac: [u8; 6],
        hg_mac: [u8; 6],
        rpc_tx: SyncSender<RpcRequest>,
    ) -> u64 {
        let mut gen_guard = self.next_generation.lock().unwrap();
        *gen_guard = gen_guard.saturating_add(1).max(1);
        let generation = *gen_guard;
        drop(gen_guard);

        let now = now_secs();
        let record = PeerRecord {
            state: SessionState::Online,
            generation,
            last_heartbeat_at: now,
            peer_device_id: crc32(&peer_mac),
            hg_device_id: crc32(&hg_mac),
            rpc_tx: Some(rpc_tx),
        };
        self.peers.lock().unwrap().insert(mac_key.into(), record);
        crate::provisioning::controller::wake();
        generation
    }

    pub fn touch_heartbeat(&self, mac_key: &str, generation: u64) {
        if let Some(record) = self.peers.lock().unwrap().get_mut(mac_key) {
            if record.generation == generation && record.rpc_tx.is_some() {
                record.last_heartbeat_at = now_secs();
                record.state = SessionState::Online;
            }
        }
    }

    pub fn mark_disconnected(&self, mac_key: &str, generation: u64, reconnecting: bool) {
        let mut changed = false;
        if let Some(record) = self.peers.lock().unwrap().get_mut(mac_key) {
            if record.generation == generation {
                record.rpc_tx = None;
                record.state = if reconnecting {
                    SessionState::Reconnecting
                } else {
                    SessionState::Offline
                };
                changed = true;
            }
        }
        if changed {
            crate::provisioning::controller::wake();
        }
    }

    pub fn is_generation_current(&self, mac_key: &str, generation: u64) -> bool {
        self.peers
            .lock()
            .unwrap()
            .get(mac_key)
            .is_some_and(|record| record.generation == generation && record.rpc_tx.is_some())
    }

    pub fn snapshot(&self, mac_key: &str) -> Option<SessionSummary> {
        self.peers
            .lock()
            .unwrap()
            .get(mac_key)
            .map(|record| SessionSummary {
                key: mac_key.to_string(),
                state: record.state,
                generation: record.generation,
                last_heartbeat_at: record.last_heartbeat_at,
                peer_device_id: record.peer_device_id,
                hg_device_id: record.hg_device_id,
            })
    }

    pub fn is_online(&self, mac_key: &str) -> bool {
        self.peers
            .lock()
            .unwrap()
            .get(mac_key)
            .is_some_and(|record| record.state == SessionState::Online && record.rpc_tx.is_some())
    }

    /// Resolve a unique fresh online SmartLink session for `optical_sn` using the
    /// latest O5 ONU topology and bridge FDB table. Fails closed if topology is stale/missing,
    /// the ONU is not in O5, heartbeat timed out, or multiple active sessions share the ONU.
    pub fn resolve_for_optical_sn(
        &self,
        optical_sn: &str,
        now: u64,
    ) -> Result<Option<SessionSummary>, &'static str> {
        let topo = self.topology.lock().unwrap().clone();
        if topo.error.is_some() {
            return Err("ONU FDB link topology unavailable");
        }
        let Some(updated_at) = topo.updated_at else {
            return Ok(None);
        };
        if updated_at > now || now - updated_at > TOPOLOGY_FRESHNESS_SECS {
            return Ok(None);
        }
        if !topo.online_onus.contains(optical_sn) {
            return Ok(None);
        }
        let peers = self.peers.lock().unwrap();
        let mut matches = peers.iter().filter(|(mac_key, record)| {
            record.state == SessionState::Online
                && record.rpc_tx.is_some()
                && record.last_heartbeat_at <= now
                && now - record.last_heartbeat_at <= HEARTBEAT_TIMEOUT_SECS
                && topo
                    .links
                    .get(mac_key.as_str())
                    .is_some_and(|sn| sn == optical_sn)
        });
        match (matches.next(), matches.next()) {
            (None, _) => Ok(None),
            (Some((mac_key, record)), None) => Ok(Some(SessionSummary {
                key: mac_key.clone(),
                state: record.state,
                generation: record.generation,
                last_heartbeat_at: record.last_heartbeat_at,
                peer_device_id: record.peer_device_id,
                hg_device_id: record.hg_device_id,
            })),
            _ => Err("multiple active SmartLink peers originate from this ONU; identity ambiguous"),
        }
    }

    pub fn online_count(&self, now: u64) -> usize {
        self.peers
            .lock()
            .unwrap()
            .values()
            .filter(|record| {
                record.state == SessionState::Online
                    && record.rpc_tx.is_some()
                    && record.last_heartbeat_at <= now
                    && now - record.last_heartbeat_at <= HEARTBEAT_TIMEOUT_SECS
            })
            .count()
    }

    /// Execute one serialized RPC call against the active session matching `mac_key`
    /// and `expected_generation`.
    pub fn call_rpc(
        &self,
        mac_key: &str,
        expected_generation: u64,
        frame: Frame,
        action: &str,
    ) -> io::Result<Frame> {
        let sender = {
            let guard = self.peers.lock().unwrap();
            let record = guard.get(mac_key).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "SmartLink peer not registered")
            })?;
            if record.generation != expected_generation {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "SmartLink session generation rotated",
                ));
            }
            if record.state != SessionState::Online {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "SmartLink peer session offline",
                ));
            }
            record.rpc_tx.clone().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "SmartLink RPC channel unavailable",
                )
            })?
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        sender
            .send(RpcRequest {
                frame,
                action: action.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "SmartLink session worker stopped",
                )
            })?;
        reply_rx
            .recv_timeout(RPC_CALL_TIMEOUT + Duration::from_secs(2))
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SmartLink RPC reply timed out"))?
    }
}

/// Synchronous `SmartLinkRpc` client backed by a registered persistent session.
pub struct RegistryRpcClient {
    registry: SmartLinkRegistry,
    peer_key: String,
    expected_generation: u64,
    pub src: Address,
    pub dst: Address,
}

impl RegistryRpcClient {
    fn from_summary(registry: SmartLinkRegistry, summary: SessionSummary) -> io::Result<Self> {
        if summary.state != SessionState::Online {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "SmartLink peer session not ready",
            ));
        }
        Ok(Self {
            registry,
            peer_key: summary.key,
            expected_generation: summary.generation,
            src: Address {
                device: summary.hg_device_id,
                service: HG_SERVICE_ID,
            },
            dst: Address {
                device: summary.peer_device_id,
                service: AP_WIFI_SERVICE_ID,
            },
        })
    }

    #[cfg(test)]
    pub fn bind_mac(registry: SmartLinkRegistry, mac_key: &str) -> io::Result<Self> {
        let summary = registry.snapshot(mac_key).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "SmartLink peer not connected")
        })?;
        Self::from_summary(registry, summary)
    }

    pub fn bind_optical(
        registry: SmartLinkRegistry,
        optical_sn: &str,
        now: u64,
    ) -> io::Result<Self> {
        let resolved = registry
            .resolve_for_optical_sn(optical_sn, now)
            .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason))?;
        let summary = resolved.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "SmartLink peer not online or unassociated with optical ONU",
            )
        })?;
        Self::from_summary(registry, summary)
    }

    pub fn generation(&self) -> u64 {
        self.expected_generation
    }
}

impl SmartLinkRpc for RegistryRpcClient {
    fn call(&mut self, req: Frame, action_name: &str) -> io::Result<Frame> {
        self.registry
            .call_rpc(&self.peer_key, self.expected_generation, req, action_name)
    }
}

pub(crate) use crate::net_util::now_secs;

/// Canonical 12-hex uppercase MAC key matching `link_identity::discover`.
pub fn format_mac_key(mac: &[u8; 6]) -> String {
    format!(
        "{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

#[derive(Default)]
struct RuntimeState {
    active_config: Option<SmartLinkServiceConfig>,
    phase: &'static str,
    last_error: Option<String>,
    controller: Option<RuntimeController>,
}

static RUNTIME_STATE: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
static REGISTRY: OnceLock<SmartLinkRegistry> = OnceLock::new();

fn runtime_state() -> &'static Mutex<RuntimeState> {
    RUNTIME_STATE.get_or_init(|| {
        Mutex::new(RuntimeState {
            phase: "disabled",
            ..RuntimeState::default()
        })
    })
}

fn set_runtime_phase(phase: &'static str, error: Option<String>) {
    if let Ok(mut st) = runtime_state().lock() {
        st.phase = phase;
        st.last_error = error;
    }
}

pub fn global_registry() -> &'static SmartLinkRegistry {
    REGISTRY.get_or_init(SmartLinkRegistry::new)
}

pub struct RuntimeController {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl RuntimeController {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Configure and apply the persistent SmartLink runtime from UCI settings.
/// Leaves any active session untouched if the effective config is unchanged.
pub fn configure(cfg: &crate::provisioning::model::SmartLinkConfig) {
    let service_cfg = SmartLinkServiceConfig::from(cfg);
    if !service_cfg.enabled {
        stop_runtime();
        let mut guard = runtime_state().lock().unwrap();
        guard.active_config = None;
        guard.phase = "disabled";
        guard.last_error = None;
        return;
    }

    {
        let guard = runtime_state().lock().unwrap();
        if guard.active_config.as_ref() == Some(&service_cfg)
            && guard.controller.is_some()
            && !matches!(guard.phase, "error" | "disabled")
        {
            return;
        }
    }

    match start_runtime(service_cfg.clone()) {
        Ok(true) => {
            let mut guard = runtime_state().lock().unwrap();
            guard.active_config = Some(service_cfg);
        }
        Ok(false) => {
            let mut guard = runtime_state().lock().unwrap();
            guard.active_config = None;
            guard.phase = "disabled";
            guard.last_error = None;
        }
        Err(err) => {
            stop_runtime();
            let mut guard = runtime_state().lock().unwrap();
            guard.active_config = Some(service_cfg);
            guard.phase = "error";
            guard.last_error = Some(err);
        }
    }
}

/// Start the background SmartLink discovery and TLS session listener if enabled and
/// credentials exist. Fails closed if `enabled=true` and configuration/files are invalid.
pub fn start_runtime(config: SmartLinkServiceConfig) -> Result<bool, String> {
    if !config.enabled {
        return Ok(false);
    }
    config.validate()?;
    for (name, path) in [
        ("cert", &config.cert_der_path),
        ("ca", &config.ca_der_path),
        ("key", &config.key_pkcs8_der_path),
    ] {
        if !Path::new(path).is_file() {
            return Err(format!("smartlink {name} credential file missing"));
        }
    }

    let existing = runtime_state().lock().unwrap().controller.take();
    if let Some(prev) = existing {
        prev.stop();
    }

    {
        let mut guard = runtime_state().lock().unwrap();
        guard.active_config = Some(config.clone());
        guard.phase = "starting";
        guard.last_error = None;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = stop.clone();
    let registry = global_registry().clone();
    let worker_cfg = config;
    let worker = thread::Builder::new()
        .name("smartlink-svc".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            if let Err(err) = linux::run_service_loop(&worker_cfg, &registry, &stop_worker) {
                set_runtime_phase("error", Some(err.to_string()));
                eprintln!("[-] SmartLink runtime loop stopped: {err}");
            }
            #[cfg(not(target_os = "linux"))]
            let _ = (worker_cfg, registry, stop_worker);
        })
        .map_err(|e| {
            set_runtime_phase(
                "error",
                Some(format!("spawn smartlink service thread: {e}")),
            );
            format!("spawn smartlink service thread: {e}")
        })?;

    runtime_state().lock().unwrap().controller = Some(RuntimeController {
        stop,
        worker: Some(worker),
    });
    Ok(true)
}

pub fn stop_runtime() {
    let existing = runtime_state().lock().unwrap().controller.take();
    if let Some(controller) = existing {
        controller.stop();
    }
    let mut guard = runtime_state().lock().unwrap();
    guard.phase = "disabled";
    guard.last_error = None;
}

pub fn runtime_active() -> bool {
    runtime_state()
        .lock()
        .is_ok_and(|guard| guard.controller.is_some())
}

/// Redacted per-device SmartLink reachability snapshot (omits MACs, IPs, and SNs).
pub fn device_view(optical_sn: &str, optical_online: bool, now: u64) -> Value {
    if !optical_online {
        return json!({
            "state": "waiting_optical",
            "optical_online": false,
        });
    }
    match global_registry().resolve_for_optical_sn(optical_sn, now) {
        Ok(Some(summary)) => json!({
            "state": "online",
            "optical_online": true,
            "generation": summary.generation,
            "heartbeat_age_seconds": now.saturating_sub(summary.last_heartbeat_at),
            "peer_device_id": format!("{:08x}", summary.peer_device_id),
        }),
        Ok(None) => json!({
            "state": "waiting_transport",
            "optical_online": true,
        }),
        Err(reason) => json!({
            "state": "ambiguous_or_unavailable",
            "optical_online": true,
            "reason": reason,
        }),
    }
}

/// Redacted global SmartLink runtime status snapshot for `fttrctl status`.
pub fn global_view() -> Value {
    let now = now_secs();
    let st = runtime_state().lock().unwrap();
    json!({
        "enabled": st.active_config.as_ref().is_some_and(|c| c.enabled),
        "state": if st.phase.is_empty() { "disabled" } else { st.phase },
        "port": VERIFIED_TLS_PORT,
        "capability": format!("0x{:x}", VERIFIED_DISCOVERY_CAPABILITY),
        "active_sessions": global_registry().online_count(now),
        "error": st.last_error,
    })
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::smartlink::discovery::{open_raw_discovery_socket, poll_inbound_discovery_frame};
    use crate::smartlink::parse_mac;
    use std::ffi::CStr;

    struct SessionSlotGuard(Arc<AtomicUsize>);
    impl Drop for SessionSlotGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn resolve_interface_mac(interface: &str) -> Option<[u8; 6]> {
        let raw = fs::read_to_string(format!("/sys/class/net/{interface}/address")).ok()?;
        let mac = parse_mac(raw.trim()).ok()?;
        crate::net_util::is_unicast_mac(mac).then_some(mac)
    }

    fn resolve_interface_ipv4(interface: &str) -> Option<Ipv4Addr> {
        let mut ifaddrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if unsafe { libc::getifaddrs(&mut ifaddrs) } != 0 || ifaddrs.is_null() {
            return None;
        }
        let mut cur = ifaddrs;
        let mut found = None;
        while !cur.is_null() {
            let ifa = unsafe { &*cur };
            if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
                if let Ok(name) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() {
                    let family = unsafe { (*ifa.ifa_addr).sa_family };
                    if name == interface && i32::from(family) == libc::AF_INET {
                        let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                        let octets = sin.sin_addr.s_addr.to_ne_bytes();
                        let ip = Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3]);
                        if crate::net_util::is_unicast_ipv4(ip) {
                            found = Some(ip);
                            break;
                        }
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        unsafe { libc::freeifaddrs(ifaddrs) };
        found
    }

    fn wait_for_local_identity(
        config: &SmartLinkServiceConfig,
        stop: &AtomicBool,
    ) -> Option<(Ipv4Addr, [u8; 6])> {
        while !stop.load(Ordering::Acquire) {
            let ip = config
                .local_ip
                .or_else(|| resolve_interface_ipv4(&config.interface));
            let mac = config
                .local_mac
                .or_else(|| resolve_interface_mac(&config.interface));
            if let (Some(ip), Some(mac)) = (ip, mac) {
                return Some((ip, mac));
            }
            set_runtime_phase(
                "waiting_interface",
                Some(format!(
                    "waiting for unicast IPv4 and MAC on {}",
                    config.interface
                )),
            );
            for _ in 0..10 {
                if stop.load(Ordering::Acquire) {
                    return None;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        None
    }

    pub(super) fn run_service_loop(
        config: &SmartLinkServiceConfig,
        registry: &SmartLinkRegistry,
        stop: &Arc<AtomicBool>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some((local_ip, local_mac)) = wait_for_local_identity(config, stop) else {
            return Ok(());
        };
        let cert = CertificateDer::from(fs::read(&config.cert_der_path)?);
        let ca = CertificateDer::from(fs::read(&config.ca_der_path)?);
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(fs::read(
            &config.key_pkcs8_der_path,
        )?));
        let mut roots = RootCertStore::empty();
        roots.add(ca)?;
        let tls_config =
            build_server_config(vec![cert], key, Arc::new(roots), config.allow_expired_certs)?;

        let response =
            hg_discovery_response(&DISCOVERY_REQUEST, local_ip, local_mac, config.capability)?;
        let listener = TcpListener::bind(SocketAddrV4::new(local_ip, config.port))?;
        listener.set_nonblocking(true)?;
        let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT))?;
        let mut raw = open_raw_discovery_socket(&config.interface)?;
        set_runtime_phase("listening", None);

        let mut buf = [0u8; 2048];
        let mut discovery_peers: BTreeMap<Ipv4Addr, (DiscoveryPeer, Instant)> = BTreeMap::new();
        let active_sessions = Arc::new(AtomicUsize::new(0));
        let mut workers: Vec<JoinHandle<()>> = Vec::new();

        while !stop.load(Ordering::Acquire) {
            workers.retain(|h| !h.is_finished());

            let polled = match poll_inbound_discovery_frame(&raw, &mut buf, 100) {
                Ok(frame) => frame,
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(code)
                            if code == libc::ENETDOWN
                                || code == libc::ENODEV
                                || code == libc::ENXIO
                                || code == libc::EINTR
                    ) =>
                {
                    thread::sleep(Duration::from_millis(200));
                    if let Ok(reopened) = open_raw_discovery_socket(&config.interface) {
                        raw = reopened;
                    }
                    None
                }
                Err(_) => None,
            };
            if let Some(frame) = polled {
                if let Some(peer) = parse_discovery_frame(frame, None) {
                    let now_inst = Instant::now();
                    discovery_peers.retain(|_, (_, seen)| {
                        now_inst.duration_since(*seen) <= DISCOVERY_PEER_TTL
                    });
                    if discovery_peers.len() >= MAX_DISCOVERY_PEERS
                        && !discovery_peers.contains_key(&peer.ip)
                    {
                        if let Some(oldest_ip) = discovery_peers
                            .iter()
                            .min_by_key(|(_, (_, seen))| *seen)
                            .map(|(ip, _)| *ip)
                        {
                            discovery_peers.remove(&oldest_ip);
                        }
                    }
                    discovery_peers.insert(peer.ip, (peer, now_inst));
                    let _ = udp.send_to(&response, SocketAddrV4::new(peer.ip, peer.port));
                }
            }

            loop {
                match listener.accept() {
                    Ok((mut stream, peer_addr)) => {
                        let std::net::IpAddr::V4(peer_v4) = peer_addr.ip() else {
                            continue;
                        };
                        let now_inst = Instant::now();
                        discovery_peers.retain(|_, (_, seen)| {
                            now_inst.duration_since(*seen) <= DISCOVERY_PEER_TTL
                        });
                        let Some((disc_peer, _)) = discovery_peers.get(&peer_v4).copied() else {
                            continue;
                        };
                        if active_sessions.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_SESSIONS
                        {
                            active_sessions.fetch_sub(1, Ordering::AcqRel);
                            continue;
                        }
                        let slot_guard = SessionSlotGuard(active_sessions.clone());
                        let reg = registry.clone();
                        let stop_conn = stop.clone();
                        let tls_cfg = tls_config.clone();
                        if let Ok(handle) =
                            thread::Builder::new()
                                .name("smartlink-conn".into())
                                .spawn(move || {
                                    let _slot_guard = slot_guard;
                                    let device_id = crc32(&disc_peer.mac);
                                    if let Err(err) = serve_connection(
                                        local_ip,
                                        local_mac,
                                        &reg,
                                        &stop_conn,
                                        &tls_cfg,
                                        &mut stream,
                                        disc_peer,
                                    ) {
                                        eprintln!(
                                            "[-] SmartLink session ended (device_id={device_id:08x}): {}",
                                            err.kind()
                                        );
                                    }
                                })
                        {
                            workers.push(handle);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                        break;
                    }
                }
            }
        }

        for worker in workers {
            let _ = worker.join();
        }
        Ok(())
    }

    fn serve_connection(
        local_ip: Ipv4Addr,
        local_mac: [u8; 6],
        registry: &SmartLinkRegistry,
        stop: &AtomicBool,
        tls_config: &Arc<rustls::ServerConfig>,
        stream: &mut std::net::TcpStream,
        disc_peer: DiscoveryPeer,
    ) -> io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;

        let mut tls = ServerConnection::new(tls_config.clone())
            .map_err(|e| io::Error::other(format!("tls state: {e}")))?;
        let handshake_deadline = Instant::now() + Duration::from_secs(10);
        while tls.is_handshaking() {
            if stop.load(Ordering::Acquire) || Instant::now() >= handshake_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TLS handshake timeout or shutdown",
                ));
            }
            match tls.complete_io(stream) {
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(e),
            }
        }

        let peer_key = format_mac_key(&disc_peer.mac);
        let mut session = AddressSession::new(local_ip, local_mac)?;
        let mut frame_reader = FrameReader::new();
        let mut tls_stream = Stream::new(&mut tls, stream);
        let (rpc_tx, rpc_rx) = mpsc::sync_channel::<RpcRequest>(8);
        let mut registered_gen: Option<u64> = None;
        let mut identity_verified = false;
        let mut address_answered = false;
        let setup_deadline = Instant::now() + SETUP_DEADLINE;
        let mut last_activity = Instant::now();
        let mut reconnecting_on_exit = true;

        while !stop.load(Ordering::Acquire) {
            if let Some(generation) = registered_gen {
                if !registry.is_generation_current(&peer_key, generation)
                    || last_activity.elapsed() > Duration::from_secs(HEARTBEAT_TIMEOUT_SECS)
                {
                    reconnecting_on_exit = false;
                    break;
                }
                if let Ok(req) = rpc_rx.try_recv() {
                    let result = dispatch_rpc(
                        &mut tls_stream,
                        &mut frame_reader,
                        &mut session,
                        req.frame,
                        &req.action,
                        &mut last_activity,
                        || registry.touch_heartbeat(&peer_key, generation),
                    );
                    let succeeded = result.is_ok();
                    let _ = req.reply.send(result);
                    if !succeeded {
                        // Close after RPC timeout or transport error so stale bytes never desync later calls.
                        break;
                    }
                    continue;
                }
            } else if Instant::now() >= setup_deadline {
                break;
            }

            let frame = match frame_reader.read_frame(&mut tls_stream) {
                Ok(frame) => frame,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    if let Some(generation) = registered_gen.take() {
                        registry.mark_disconnected(&peer_key, generation, true);
                    }
                    return Err(e);
                }
            };

            if let Some(notify) = parse_address_notify(&frame) {
                if notify.mac == disc_peer.mac
                    && notify.crc_matches_mac()
                    && notify.header_matches_descriptor()
                {
                    identity_verified = true;
                    last_activity = Instant::now();
                    if address_answered && registered_gen.is_none() {
                        registered_gen = Some(registry.register_online(
                            peer_key.clone(),
                            disc_peer.mac,
                            local_mac,
                            rpc_tx.clone(),
                        ));
                    }
                }
                continue;
            }

            match session.handle(frame) {
                Event::AddressResponse(reply) => {
                    use io::Write;
                    reply.write_to(&mut tls_stream)?;
                    tls_stream.flush()?;
                    address_answered = true;
                    last_activity = Instant::now();
                    if identity_verified && registered_gen.is_none() {
                        registered_gen = Some(registry.register_online(
                            peer_key.clone(),
                            disc_peer.mac,
                            local_mac,
                            rpc_tx.clone(),
                        ));
                    }
                }
                Event::Notification { message_id, .. } => {
                    last_activity = Instant::now();
                    if message_id == HEARTBEAT_NOTIFY {
                        if let Some(generation) = registered_gen {
                            registry.touch_heartbeat(&peer_key, generation);
                        }
                    }
                }
                Event::Unsupported => {
                    reconnecting_on_exit = false;
                    break;
                }
                Event::Response(_) => {}
            }
        }

        if let Some(generation) = registered_gen {
            registry.mark_disconnected(
                &peer_key,
                generation,
                reconnecting_on_exit && !stop.load(Ordering::Acquire),
            );
        }
        Ok(())
    }

    fn dispatch_rpc<S: io::Read + io::Write>(
        tls_stream: &mut S,
        frame_reader: &mut FrameReader,
        session: &mut AddressSession,
        req: Frame,
        action_name: &str,
        last_activity: &mut Instant,
        mut on_heartbeat: impl FnMut(),
    ) -> io::Result<Frame> {
        req.write_to(tls_stream)?;
        tls_stream.flush()?;
        let deadline = Instant::now() + RPC_CALL_TIMEOUT;
        while Instant::now() < deadline {
            let frame = match frame_reader.read_frame(tls_stream) {
                Ok(frame) => frame,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            match session.handle(frame) {
                Event::Response(resp) if is_wifi_action_response(&req, &resp, action_name) => {
                    *last_activity = Instant::now();
                    return Ok(resp);
                }
                Event::Notification { message_id, .. } => {
                    *last_activity = Instant::now();
                    if message_id == HEARTBEAT_NOTIFY {
                        on_heartbeat();
                    }
                }
                Event::Unsupported => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported frame during SmartLink RPC",
                    ));
                }
                _ => {}
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("timeout waiting for {action_name} response"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smartlink::framing::Kind;
    use crate::smartlink::session::{get_device_info_request, parse_device_info_response};

    #[test]
    fn service_config_fails_closed_on_missing_or_unverified_settings() {
        let mut cfg = SmartLinkServiceConfig::default();
        assert!(cfg.validate().is_ok());

        cfg.enabled = true;
        assert!(cfg.validate().is_err());

        cfg.cert_der_path = "/etc/fttr/smartlink/leaf.der".into();
        cfg.ca_der_path = "/etc/fttr/smartlink/ca.der".into();
        cfg.key_pkcs8_der_path = "/etc/fttr/smartlink/key.der".into();
        assert!(cfg.validate().is_ok());

        cfg.local_ip = Some(Ipv4Addr::new(0, 0, 0, 0));
        assert!(cfg.validate().is_err());
        cfg.local_ip = Some(Ipv4Addr::new(192, 0, 2, 1));
        cfg.local_mac = Some([0x02, 0, 0, 0, 0, 1]);
        assert!(cfg.validate().is_ok());

        cfg.port = 38443;
        assert!(cfg.validate().is_err());
        cfg.port = VERIFIED_TLS_PORT;

        cfg.cert_der_path = "../escape.der".into();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn registry_binds_optical_topology_enforces_service3_and_rejects_stale_or_ambiguous_peers() {
        let reg = SmartLinkRegistry::new();
        let peer_mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let hg_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let mac_key = format_mac_key(&peer_mac);
        let (tx, rx) = mpsc::sync_channel::<RpcRequest>(2);

        let gen1 = reg.register_online(mac_key.clone(), peer_mac, hg_mac, tx);
        assert!(reg.is_online(&mac_key));

        let now = now_secs();
        // Without O5 topology mapping, optical_sn lookup must fail closed.
        assert!(RegistryRpcClient::bind_optical(reg.clone(), "HWTC0000CAF1", now).is_err());

        // Map MAC -> HWTC0000CAF1 while ONU is online in O5.
        reg.update_topology(
            BTreeSet::from(["HWTC0000CAF1".into()]),
            Ok(BTreeMap::from([(mac_key.clone(), "HWTC0000CAF1".into())])),
            now,
        );

        let mut client = RegistryRpcClient::bind_optical(reg.clone(), "HWTC0000CAF1", now).unwrap();
        assert_eq!(client.generation(), gen1);
        assert_eq!(client.src.service, HG_SERVICE_ID);
        assert_eq!(client.dst.service, AP_WIFI_SERVICE_ID);
        assert_eq!(client.dst.device, crc32(&peer_mac));

        let worker = thread::spawn(move || {
            let req = rx.recv().unwrap();
            assert_eq!(req.action, "GetDeviceInfo");
            assert_eq!(req.frame.header.destination.service, AP_WIFI_SERVICE_ID);
            let mut resp = req.frame.clone();
            resp.header.kind = Kind::Response;
            resp.header.source = Address {
                device: req.frame.header.destination.device,
                service: 19, // resolved AP handler ProcID != 3
            };
            resp.header.destination = req.frame.header.source;
            resp.payload = vec![0; 28];
            resp.payload.extend_from_slice(
                b"<GetDeviceInfo><NewNetworkSyncCode>4</NewNetworkSyncCode></GetDeviceInfo>\0",
            );
            let _ = req.reply.send(Ok(resp));
        });

        let req = get_device_info_request(client.src, client.dst, 1, 1).unwrap();
        let resp = client.call(req, "GetDeviceInfo").unwrap();
        assert_eq!(
            parse_device_info_response(&resp).unwrap().sync_code,
            Some(4)
        );
        worker.join().unwrap();

        // Stale heartbeat (> 90s) makes optical resolution unavailable even before disconnect.
        assert!(reg
            .resolve_for_optical_sn("HWTC0000CAF1", now + HEARTBEAT_TIMEOUT_SECS + 1)
            .unwrap()
            .is_none());

        // Offline ONU (absent from online_onus) must fail closed even while peer is Online.
        reg.update_topology(
            BTreeSet::new(),
            Ok(BTreeMap::from([(mac_key.clone(), "HWTC0000CAF1".into())])),
            now,
        );
        assert!(reg
            .resolve_for_optical_sn("HWTC0000CAF1", now)
            .unwrap()
            .is_none());

        // Ambiguous two online sessions on the same ONU must fail closed with Err.
        let peer_mac2 = [0x02, 0x11, 0x22, 0x33, 0x44, 0x56];
        let mac_key2 = format_mac_key(&peer_mac2);
        let (tx_b, _rx_b) = mpsc::sync_channel::<RpcRequest>(1);
        let gen_b = reg.register_online(mac_key2.clone(), peer_mac2, hg_mac, tx_b);
        assert!(gen_b > gen1);
        reg.update_topology(
            BTreeSet::from(["HWTC0000CAF1".into()]),
            Ok(BTreeMap::from([
                (mac_key.clone(), "HWTC0000CAF1".into()),
                (mac_key2, "HWTC0000CAF1".into()),
            ])),
            now_secs(),
        );
        assert!(reg
            .resolve_for_optical_sn("HWTC0000CAF1", now_secs())
            .is_err());

        // Disconnecting first peer leaves a single unambiguous online peer for HWTC0000CAF1.
        reg.mark_disconnected(&mac_key, gen1, true);
        assert!(!reg.is_online(&mac_key));
        let bound2 =
            RegistryRpcClient::bind_optical(reg.clone(), "HWTC0000CAF1", now_secs()).unwrap();
        assert_eq!(bound2.generation(), gen_b);

        // Stale client from gen1 must fail closed against rotated/disconnected session.
        let req2 = get_device_info_request(client.src, client.dst, 2, 1).unwrap();
        assert!(client.call(req2, "GetDeviceInfo").is_err());
    }

    #[test]
    fn multiple_concurrent_sessions_dispatch_independently() {
        let reg = SmartLinkRegistry::new();
        let hg_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let mac1 = [0x02, 0xaa, 0x00, 0x00, 0x00, 0x01];
        let mac2 = [0x02, 0xaa, 0x00, 0x00, 0x00, 0x02];
        let k1 = format_mac_key(&mac1);
        let k2 = format_mac_key(&mac2);
        let (tx1, rx1) = mpsc::sync_channel::<RpcRequest>(2);
        let (tx2, rx2) = mpsc::sync_channel::<RpcRequest>(2);
        reg.register_online(k1.clone(), mac1, hg_mac, tx1);
        reg.register_online(k2.clone(), mac2, hg_mac, tx2);

        let now = now_secs();
        reg.update_topology(
            BTreeSet::from(["HWTC0000CAF1".into(), "HWTC0000CAF2".into()]),
            Ok(BTreeMap::from([
                (k1, "HWTC0000CAF1".into()),
                (k2, "HWTC0000CAF2".into()),
            ])),
            now,
        );

        let w1 = thread::spawn(move || {
            let req = rx1.recv().unwrap();
            let mut resp = req.frame.clone();
            resp.header.kind = Kind::Response;
            resp.payload = vec![0; 28];
            resp.payload.extend_from_slice(
                b"<GetDeviceInfo><NewNetworkSyncCode>11</NewNetworkSyncCode></GetDeviceInfo>\0",
            );
            let _ = req.reply.send(Ok(resp));
        });
        let w2 = thread::spawn(move || {
            let req = rx2.recv().unwrap();
            let mut resp = req.frame.clone();
            resp.header.kind = Kind::Response;
            resp.payload = vec![0; 28];
            resp.payload.extend_from_slice(
                b"<GetDeviceInfo><NewNetworkSyncCode>22</NewNetworkSyncCode></GetDeviceInfo>\0",
            );
            let _ = req.reply.send(Ok(resp));
        });

        let mut c1 = RegistryRpcClient::bind_optical(reg.clone(), "HWTC0000CAF1", now).unwrap();
        let mut c2 = RegistryRpcClient::bind_optical(reg, "HWTC0000CAF2", now).unwrap();
        let r1 = c1
            .call(
                get_device_info_request(c1.src, c1.dst, 1, 1).unwrap(),
                "GetDeviceInfo",
            )
            .unwrap();
        let r2 = c2
            .call(
                get_device_info_request(c2.src, c2.dst, 1, 1).unwrap(),
                "GetDeviceInfo",
            )
            .unwrap();
        assert_eq!(parse_device_info_response(&r1).unwrap().sync_code, Some(11));
        assert_eq!(parse_device_info_response(&r2).unwrap().sync_code, Some(22));
        w1.join().unwrap();
        w2.join().unwrap();
    }
}
