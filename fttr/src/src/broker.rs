//! Process-owned MQTT 3.1.1 broker. rumqttd has no public shutdown handle:
//! after threads start, any startup/supervision failure must terminate the process.
//!
//! Security boundary: rumqttd binds ONLY to loopback listeners. Any non-loopback
//! LAN listener is fronted by `lan_guard`, an explicit IPv4-bound MQTT 3.1.1
//! filtering proxy that enforces FTTR bridge-port peer admission (ARP + FDB) and
//! strict sub-ONU topic/MAC isolation so arbitrary LAN hosts cannot publish
//! commands to sub-ONUs or eavesdrop on telemetry/command responses.
use std::collections::HashMap;
use std::future::Future;
use std::io::Read as _;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant as StdInstant, SystemTime, UNIX_EPOCH};

use rumqttc::{AsyncClient, Event, Packet, QoS, SubscribeReasonCode};
use rumqttd::protocol::v4::{FixedHeader, PacketType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener as TokioTcpListener, TcpStream as TokioTcpStream};
use tokio::sync::Semaphore;

const MAX_REMAINING_BYTES: usize = crate::mqtt_limits::MAX_PACKET_BYTES - 5;
// Keep rumqttd's global connection pool comfortably larger than LAN + probe limits
// so loopback fttrd clients (telemetry/commands) and LocalProbe can never be starved.
const RUMQTTD_MAX_CONNECTIONS: usize = 96;
const MAX_LAN_CONNECTIONS: usize = 48;
const MAX_LOCAL_PROBE_CONNECTIONS: usize = 8;
const MAX_PENDING_ARP_ADMISSIONS: usize = 8;
const MAX_PENDING_ARP_PER_IP: usize = 2;
const MAX_CONNECTIONS_PER_PEER_MAC: usize = 4;
const MAX_CONNECTIONS_PER_PEER_IP: usize = 4;
const MAX_ONBOARDING_CONNECTIONS_PER_ONU: usize = 2;
const MAX_LAN_CLIENT_ID_BYTES: usize = 64;
const MAX_CONTROL_PACKET_BYTES: usize = 64 * 1024;
const MAX_ONBOARDING_TELEMETRY_BYTES: usize = 512 * 1024;
const MAX_ARP_TABLE_BYTES: u64 = 512 * 1024;
const LAN_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const LAN_ONBOARDING_VERIFY_TIMEOUT: Duration = Duration::from_secs(20);
const LAN_FRAME_IO_TIMEOUT: Duration = Duration::from_secs(10);
const LAN_DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const LAN_MIN_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const LAN_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const LAN_REVALIDATE_INTERVAL: Duration = Duration::from_secs(15);
const LAN_ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);
const GUARD_LOG_WINDOW: Duration = Duration::from_secs(10);
const GUARD_LOG_BURST: usize = 16;

pub struct EmbeddedBroker {
    handle: Option<JoinHandle<Result<(), String>>>,
    guard_handles: Vec<tokio::task::JoinHandle<Result<(), String>>>,
    addresses: Vec<SocketAddr>,
}

impl Drop for EmbeddedBroker {
    fn drop(&mut self) {
        for guard in self.guard_handles.drain(..) {
            guard.abort();
        }
    }
}

/// Production addresses are fixed to loopback and the current LAN IPv4.
pub fn lan_addresses(lan: &str) -> Result<Vec<SocketAddr>, String> {
    let ip: Ipv4Addr = lan
        .parse()
        .map_err(|_| "MQTT requires a LAN IPv4 address")?;
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() {
        return Err("MQTT requires a non-loopback unicast LAN IPv4 address".into());
    }
    Ok(vec![
        SocketAddr::from((Ipv4Addr::LOCALHOST, 1883)),
        SocketAddr::from((ip, 1883)),
    ])
}

fn configuration(addresses: &[SocketAddr]) -> rumqttd::Config {
    rumqttd::Config {
        router: rumqttd::RouterConfig {
            max_connections: RUMQTTD_MAX_CONNECTIONS,
            max_outgoing_packet_count: 16,
            max_segment_size: 4_194_304,
            max_segment_count: 2,
            // Probes only need a few recent messages, not hours of history.
            custom_segment: Some(HashMap::from([(
                "/fttr/health/#".into(),
                rumqttd::SegmentConfig {
                    max_segment_size: 1024,
                    max_segment_count: 2,
                },
            )])),
            ..Default::default()
        },
        v4: Some(
            addresses
                .iter()
                .enumerate()
                .map(|(i, addr)| {
                    let name = format!("fttr-mqtt-{i}");
                    (
                        name.clone(),
                        rumqttd::ServerSettings {
                            name,
                            listen: *addr,
                            tls: None,
                            next_connection_delay_ms: 1,
                            connections: rumqttd::ConnectionSettings {
                                connection_timeout_ms: 5000,
                                // Pinned v4::check compares REMAINING length, not frame length.
                                max_payload_size: MAX_REMAINING_BYTES,
                                max_inflight_count: 16,
                                auth: None,
                                external_auth: None,
                                dynamic_filters: false,
                            },
                        },
                    )
                })
                .collect::<HashMap<_, _>>(),
        ),
        // v5, WS, TLS, bridge, console, metrics and Prometheus are absent.
        ..Default::default()
    }
}

fn fatal(error: &str) -> ! {
    eprintln!("[-] Owned MQTT broker failed: {error}");
    std::process::exit(1)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PeerAdmission {
    LocalProbe,
    SubOnu { bound_mac: String, serial: String },
    OnboardingCandidate { bound_mac: String, serial: String },
    Denied(&'static str),
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct LogLimiterState {
    window_start: StdInstant,
    emitted: usize,
    suppressed: u64,
}

struct GuardLogLimiter {
    window: Duration,
    burst: usize,
    state: Mutex<LogLimiterState>,
}

impl GuardLogLimiter {
    fn new(window: Duration, burst: usize) -> Self {
        Self {
            window,
            burst,
            state: Mutex::new(LogLimiterState {
                window_start: StdInstant::now(),
                emitted: 0,
                suppressed: 0,
            }),
        }
    }

    fn default_limiter() -> Self {
        Self::new(GUARD_LOG_WINDOW, GUARD_LOG_BURST)
    }

    fn allow_at(&self, now: StdInstant) -> (bool, u64) {
        let Ok(mut state) = self.state.lock() else {
            return (false, 0);
        };
        let mut flushed_suppressed = 0;
        if now.saturating_duration_since(state.window_start) >= self.window {
            flushed_suppressed = state.suppressed;
            state.window_start = now;
            state.emitted = 0;
            state.suppressed = 0;
        }
        if state.emitted < self.burst {
            state.emitted += 1;
            (true, flushed_suppressed)
        } else {
            state.suppressed = state.suppressed.saturating_add(1);
            (false, flushed_suppressed)
        }
    }

    fn log(&self, peer_addr: SocketAddr, verb: &str, detail: &str) {
        let (emit, suppressed) = self.allow_at(StdInstant::now());
        if suppressed > 0 {
            eprintln!("[!] LAN MQTT guard suppressed {suppressed} log messages in previous window");
        }
        if emit {
            eprintln!("[!] LAN MQTT guard {verb} {peer_addr}: {detail}");
        }
    }
}

#[derive(Default)]
struct PeerCounts {
    by_ip: HashMap<Ipv4Addr, usize>,
    by_mac: HashMap<String, usize>,
    onboarding_by_serial: HashMap<String, usize>,
    pending_arp_by_ip: HashMap<Ipv4Addr, usize>,
    client_ids: HashMap<String, (String, usize)>,
}

struct PeerConnectionTracker {
    counts: Mutex<PeerCounts>,
    max_per_ip: usize,
    max_per_mac: usize,
    max_onboarding_per_onu: usize,
    max_pending_arp_per_ip: usize,
}

struct PendingArpGuard {
    tracker: Arc<PeerConnectionTracker>,
    ip: Ipv4Addr,
}

impl Drop for PendingArpGuard {
    fn drop(&mut self) {
        if let Ok(mut counts) = self.tracker.counts.lock() {
            decrement_count(&mut counts.pending_arp_by_ip, &self.ip);
        }
    }
}

struct PeerConnectionGuard {
    tracker: Arc<PeerConnectionTracker>,
    ip: Ipv4Addr,
    mac: String,
    onboarding_serial: Mutex<Option<String>>,
    claimed_client_id: Mutex<Option<String>>,
}

impl PeerConnectionGuard {
    fn release_onboarding(&self) {
        let serial = self
            .onboarding_serial
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(serial) = serial {
            if let Ok(mut counts) = self.tracker.counts.lock() {
                decrement_count(&mut counts.onboarding_by_serial, &serial);
            }
        }
    }

    fn is_client_id_claimed_by_other(&self, client_id: &str) -> Result<bool, &'static str> {
        if client_id.is_empty() {
            return Ok(false);
        }
        let counts = self
            .tracker
            .counts
            .lock()
            .map_err(|_| "peer tracker unavailable")?;
        Ok(counts
            .client_ids
            .get(client_id)
            .is_some_and(|(owner_mac, _)| owner_mac != &self.mac))
    }

    fn claim_client_id(&self, client_id: &str) -> Result<(), &'static str> {
        if client_id.is_empty() {
            return Ok(());
        }
        let mut counts = self
            .tracker
            .counts
            .lock()
            .map_err(|_| "peer tracker unavailable")?;
        if let Some((owner_mac, _)) = counts.client_ids.get(client_id) {
            if owner_mac != &self.mac {
                return Err("MQTT client_id already claimed by another sub-ONU");
            }
        }
        let mut claimed = self
            .claimed_client_id
            .lock()
            .map_err(|_| "peer tracker unavailable")?;
        if claimed.is_some() {
            return Err("MQTT client_id already bound on this connection");
        }
        let entry = counts
            .client_ids
            .entry(client_id.to_owned())
            .or_insert_with(|| (self.mac.clone(), 0));
        entry.1 += 1;
        *claimed = Some(client_id.to_owned());
        Ok(())
    }
}

impl Drop for PeerConnectionGuard {
    fn drop(&mut self) {
        let onboarding = self
            .onboarding_serial
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        let client_id = self
            .claimed_client_id
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Ok(mut counts) = self.tracker.counts.lock() {
            decrement_count(&mut counts.by_ip, &self.ip);
            decrement_count(&mut counts.by_mac, &self.mac);
            if let Some(serial) = onboarding {
                decrement_count(&mut counts.onboarding_by_serial, &serial);
            }
            if let Some(cid) = client_id {
                let remove = if let Some((_, count)) = counts.client_ids.get_mut(&cid) {
                    if *count <= 1 {
                        true
                    } else {
                        *count -= 1;
                        false
                    }
                } else {
                    false
                };
                if remove {
                    counts.client_ids.remove(&cid);
                }
            }
        }
    }
}

fn decrement_count<K: Eq + std::hash::Hash>(map: &mut HashMap<K, usize>, key: &K) {
    if let Some(entry) = map.get_mut(key) {
        if *entry <= 1 {
            map.remove(key);
        } else {
            *entry -= 1;
        }
    }
}

impl PeerConnectionTracker {
    fn new(max_per_ip: usize, max_per_mac: usize, max_onboarding_per_onu: usize) -> Self {
        Self {
            counts: Mutex::new(PeerCounts::default()),
            max_per_ip,
            max_per_mac,
            max_onboarding_per_onu,
            max_pending_arp_per_ip: MAX_PENDING_ARP_PER_IP,
        }
    }

    fn default_tracker() -> Self {
        Self::new(
            MAX_CONNECTIONS_PER_PEER_IP,
            MAX_CONNECTIONS_PER_PEER_MAC,
            MAX_ONBOARDING_CONNECTIONS_PER_ONU,
        )
    }

    fn has_ip_capacity(&self, ip: Ipv4Addr) -> bool {
        self.counts
            .lock()
            .map(|c| c.by_ip.get(&ip).copied().unwrap_or(0) < self.max_per_ip)
            .unwrap_or(false)
    }

    fn try_acquire_pending_arp(
        self: &Arc<Self>,
        ip: Ipv4Addr,
    ) -> Result<PendingArpGuard, &'static str> {
        let mut counts = self.counts.lock().map_err(|_| "peer tracker unavailable")?;
        if counts.pending_arp_by_ip.get(&ip).copied().unwrap_or(0) >= self.max_pending_arp_per_ip {
            return Err("per-IP pending ARP admission limit reached");
        }
        *counts.pending_arp_by_ip.entry(ip).or_insert(0) += 1;
        Ok(PendingArpGuard {
            tracker: Arc::clone(self),
            ip,
        })
    }

    fn try_acquire(
        self: &Arc<Self>,
        ip: Ipv4Addr,
        admission: &PeerAdmission,
    ) -> Result<PeerConnectionGuard, &'static str> {
        let (mac, onboarding_serial) = match admission {
            PeerAdmission::SubOnu { bound_mac, .. } => (bound_mac.clone(), None),
            PeerAdmission::OnboardingCandidate { bound_mac, serial } => {
                (bound_mac.clone(), Some(serial.clone()))
            }
            PeerAdmission::LocalProbe | PeerAdmission::Denied(_) => {
                return Err("peer tracker applies only to remote LAN peers");
            }
        };
        let mut counts = self.counts.lock().map_err(|_| "peer tracker unavailable")?;
        if counts.by_ip.get(&ip).copied().unwrap_or(0) >= self.max_per_ip {
            return Err("per-IP LAN MQTT connection limit reached");
        }
        if counts.by_mac.get(&mac).copied().unwrap_or(0) >= self.max_per_mac {
            return Err("per-MAC LAN MQTT connection limit reached");
        }
        if let Some(serial) = &onboarding_serial {
            if counts
                .onboarding_by_serial
                .get(serial)
                .copied()
                .unwrap_or(0)
                >= self.max_onboarding_per_onu
            {
                return Err("per-ONU onboarding MQTT connection limit reached");
            }
        }
        *counts.by_ip.entry(ip).or_insert(0) += 1;
        *counts.by_mac.entry(mac.clone()).or_insert(0) += 1;
        if let Some(serial) = &onboarding_serial {
            *counts
                .onboarding_by_serial
                .entry(serial.clone())
                .or_insert(0) += 1;
        }
        Ok(PeerConnectionGuard {
            tracker: Arc::clone(self),
            ip,
            mac,
            onboarding_serial: Mutex::new(onboarding_serial),
            claimed_client_id: Mutex::new(None),
        })
    }
}

fn is_fatal_accept_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK)
    )
}

fn interface_for_ipv4(target: Ipv4Addr) -> Option<String> {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` allocates a linked list of interface addresses and stores
    // its head in `ifap`, which is unconditionally freed by `freeifaddrs` below.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return None;
    }
    let mut found = None;
    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` walks the valid null-terminated list returned by `getifaddrs`.
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            // SAFETY: `ifa_addr` is non-null; `sa_family` is always valid to read.
            let family = unsafe { (*ifa.ifa_addr).sa_family };
            if i32::from(family) == libc::AF_INET {
                // SAFETY: `AF_INET` guarantees `ifa_addr` points to a `sockaddr_in`.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                if ip == target {
                    // SAFETY: `ifa_name` is a NUL-terminated C string from `getifaddrs`.
                    if let Ok(name) = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_str() {
                        found = Some(name.to_owned());
                        break;
                    }
                }
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `ifap` was returned by a successful `getifaddrs` call.
    unsafe { libc::freeifaddrs(ifap) };
    found
}

fn parse_arp_macs(arp_table: &str, peer_ip: Ipv4Addr, allowed_device: Option<&str>) -> Vec<String> {
    let mut macs = Vec::new();
    for line in arp_table.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let (Some(ip), Some(_hw_type), Some(flags), Some(hw_addr), Some(_mask), Some(device)) = (
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
        ) else {
            continue;
        };
        if let Some(expected_dev) = allowed_device {
            if device != expected_dev {
                continue;
            }
        }
        if ip.parse::<Ipv4Addr>().ok() != Some(peer_ip) {
            continue;
        }
        let Ok(flags_val) = u32::from_str_radix(flags.trim_start_matches("0x"), 16) else {
            continue;
        };
        // ATF_COM (0x2): completed ARP neighbor entry.
        if (flags_val & 0x2) == 0 {
            continue;
        }
        let Some(mac) = crate::mqtt_identity::normalize_target(hw_addr) else {
            continue;
        };
        let first_octet = u8::from_str_radix(&mac[..2], 16).unwrap_or(1);
        if mac == "000000000000" || (first_octet & 1) != 0 {
            continue;
        }
        if !macs.contains(&mac) {
            macs.push(mac);
        }
    }
    macs
}

fn read_arp_macs_blocking(peer_ip: Ipv4Addr, allowed_device: Option<&str>) -> Vec<String> {
    let Ok(file) = std::fs::File::open("/proc/net/arp") else {
        return Vec::new();
    };
    let mut table = String::new();
    if file
        .take(MAX_ARP_TABLE_BYTES)
        .read_to_string(&mut table)
        .is_err()
    {
        return Vec::new();
    }
    parse_arp_macs(&table, peer_ip, allowed_device)
}

async fn lookup_arp_macs_async(peer_ip: Ipv4Addr, allowed_device: Option<String>) -> Vec<String> {
    tokio::task::spawn_blocking(move || read_arp_macs_blocking(peer_ip, allowed_device.as_deref()))
        .await
        .unwrap_or_default()
}

fn admit_lan_peer_in_registry(
    peer_ip: Ipv4Addr,
    listen_ip: Ipv4Addr,
    now: u64,
    arp_lookup: impl FnOnce(Ipv4Addr) -> Vec<String>,
    registry: &crate::mqtt_identity::Registry,
) -> PeerAdmission {
    if peer_ip == listen_ip || peer_ip.is_loopback() {
        return PeerAdmission::LocalProbe;
    }
    if !registry.topology_active_at(now) {
        return PeerAdmission::Denied("FTTR topology not active or stale");
    }
    let arp_macs = arp_lookup(peer_ip);
    let [mac] = arp_macs.as_slice() else {
        return if arp_macs.is_empty() {
            PeerAdmission::Denied("peer IP has no completed ARP entry on LAN interface")
        } else {
            PeerAdmission::Denied("ambiguous ARP MAC binding for peer IP")
        };
    };
    match registry.classify_lan_mac(mac, now) {
        crate::mqtt_identity::LanMacAdmission::VerifiedSubOnu { serial } => PeerAdmission::SubOnu {
            bound_mac: mac.clone(),
            serial,
        },
        crate::mqtt_identity::LanMacAdmission::OnboardingCandidate { serial } => {
            if cfg!(feature = "device-hl202") {
                PeerAdmission::OnboardingCandidate {
                    bound_mac: mac.clone(),
                    serial,
                }
            } else {
                PeerAdmission::Denied("unverified sub-ONU onboarding unavailable")
            }
        }
        crate::mqtt_identity::LanMacAdmission::TopologyUnavailable => {
            PeerAdmission::Denied("FTTR topology not active or stale")
        }
        crate::mqtt_identity::LanMacAdmission::Denied(reason) => PeerAdmission::Denied(reason),
    }
}

async fn resolve_listen_iface_async(
    listen_ip: Ipv4Addr,
    cached: &Arc<Mutex<Option<String>>>,
) -> Option<String> {
    if let Ok(guard) = cached.lock() {
        if let Some(iface) = guard.as_ref() {
            return Some(iface.clone());
        }
    }
    let resolved = tokio::task::spawn_blocking(move || interface_for_ipv4(listen_ip))
        .await
        .ok()
        .flatten();
    if let Some(ref iface) = resolved {
        if let Ok(mut guard) = cached.lock() {
            *guard = Some(iface.clone());
        }
    }
    resolved
}

async fn admit_lan_peer_async(
    peer_ip: Ipv4Addr,
    listen_ip: Ipv4Addr,
    allowed_device: Arc<Mutex<Option<String>>>,
) -> PeerAdmission {
    if peer_ip == listen_ip || peer_ip.is_loopback() {
        return PeerAdmission::LocalProbe;
    }
    let Some(iface) = resolve_listen_iface_async(listen_ip, &allowed_device).await else {
        return PeerAdmission::Denied("LAN interface unavailable for ARP verification");
    };
    let arp_macs = lookup_arp_macs_async(peer_ip, Some(iface)).await;
    let now = unix_now_secs();
    let Ok(registry) = crate::mqtt_identity::shared().lock() else {
        return PeerAdmission::Denied("MQTT identity registry unavailable");
    };
    admit_lan_peer_in_registry(peer_ip, listen_ip, now, |_| arp_macs, &registry)
}

fn extract_exact_mac(segment: &str) -> Option<String> {
    if segment.is_empty() || segment.contains(['/', '\\', '+', '#', '\0']) || segment.contains("..")
    {
        return None;
    }
    crate::mqtt_identity::normalize_target(segment)
}

fn lan_publish_allowed(topic: &str, admission: &PeerAdmission, health_topic: &str) -> bool {
    if topic.is_empty() || topic.contains(['+', '#', '\0']) || topic.contains("..") {
        return false;
    }
    match admission {
        PeerAdmission::Denied(_) => false,
        PeerAdmission::LocalProbe => topic == health_topic,
        PeerAdmission::SubOnu { bound_mac, .. } => {
            // Stock HL202 firmware also publishes its legacy mesh inventory topic
            // to the upstream gateway broker, which QWRT redirects to this local
            // broker. Allow it only for an ARP/topology-verified bound sub-ONU.
            if topic == "lanhostmgr_ng/sub_devices" {
                return true;
            }
            if let Some(rest) = topic.strip_prefix("/fttr/maindev/data/") {
                let Some(mac) = crate::mqtt_identity::normalize_target(rest) else {
                    return false;
                };
                return bound_mac.as_str() == mac;
            }
            if let Some(rest) = topic
                .strip_prefix("/fttr/subdev/exec/")
                .or_else(|| topic.strip_prefix("/fttr/subdev/cmd/"))
            {
                let Some(mac_part) = rest.strip_suffix("/resp") else {
                    return false;
                };
                let Some(mac) = extract_exact_mac(mac_part) else {
                    return false;
                };
                return bound_mac.as_str() == mac;
            }
            false
        }
        PeerAdmission::OnboardingCandidate { bound_mac, .. } => {
            let Some(rest) = topic.strip_prefix("/fttr/maindev/data/") else {
                return false;
            };
            let Some(mac_part) = rest.strip_suffix("/fttr_data.tar.gz") else {
                return false;
            };
            let Some(mac) = extract_exact_mac(mac_part) else {
                return false;
            };
            bound_mac.as_str() == mac
        }
    }
}

fn lan_subscribe_allowed(filter: &str, admission: &PeerAdmission) -> bool {
    if filter.is_empty() || filter.contains(['+', '#', '\0']) || filter.contains("..") {
        return false;
    }
    match admission {
        PeerAdmission::Denied(_) | PeerAdmission::LocalProbe => false,
        PeerAdmission::SubOnu { bound_mac, .. } => {
            // Stock HL202 firmware subscribes to the gateway's legacy mesh topic;
            // permit only the verified bound sub-ONU to keep that connection stable.
            if filter == "lanhostmgr_ng/main_devices" {
                return true;
            }
            if filter == "/fttr/subdev/cmd/all" {
                return true;
            }
            if let Some(mac_part) = filter
                .strip_prefix("/fttr/subdev/exec/")
                .or_else(|| filter.strip_prefix("/fttr/subdev/cmd/"))
            {
                let Some(mac) = extract_exact_mac(mac_part) else {
                    return false;
                };
                return bound_mac.as_str() == mac;
            }
            false
        }
        PeerAdmission::OnboardingCandidate { bound_mac, .. } => {
            // Unverified onboarding candidates may NEVER subscribe to broadcast
            // `/fttr/subdev/cmd/all`, only to their own exact MAC command topic.
            if let Some(mac_part) = filter
                .strip_prefix("/fttr/subdev/exec/")
                .or_else(|| filter.strip_prefix("/fttr/subdev/cmd/"))
            {
                let Some(mac) = extract_exact_mac(mac_part) else {
                    return false;
                };
                return bound_mac.as_str() == mac;
            }
            false
        }
    }
}

fn verify_onboarding_telemetry(payload: &[u8], bound_mac: &str, expected_serial: &str) -> bool {
    #[cfg(feature = "device-hl202")]
    {
        if payload.len() > MAX_ONBOARDING_TELEMETRY_BYTES {
            return false;
        }
        let Ok(report) = crate::devices::hl202::telemetry::parse(payload) else {
            return false;
        };
        let Some((claimed_serial, claimed_mac)) =
            crate::devices::hl202::telemetry::identity_claim(&report, bound_mac)
        else {
            return false;
        };
        claimed_serial == expected_serial && claimed_mac == bound_mac
    }
    #[cfg(not(feature = "device-hl202"))]
    {
        let _ = (payload, bound_mac, expected_serial);
        false
    }
}

fn is_session_still_valid(
    expected_mac: &str,
    expected_serial: &str,
    already_verified: bool,
    current: &PeerAdmission,
) -> (bool, bool) {
    match current {
        PeerAdmission::SubOnu { bound_mac, serial }
            if bound_mac == expected_mac && serial == expected_serial =>
        {
            (true, true)
        }
        PeerAdmission::OnboardingCandidate { bound_mac, serial }
            if !already_verified && bound_mac == expected_mac && serial == expected_serial =>
        {
            (true, false)
        }
        _ => (false, already_verified),
    }
}

fn read_mqtt_str<'a>(input: &'a [u8], pos: &mut usize) -> Result<&'a str, &'static str> {
    if input.len().saturating_sub(*pos) < 2 {
        return Err("truncated MQTT string length");
    }
    let len = u16::from_be_bytes([input[*pos], input[*pos + 1]]) as usize;
    *pos += 2;
    if input.len().saturating_sub(*pos) < len {
        return Err("truncated MQTT string bytes");
    }
    let text = std::str::from_utf8(&input[*pos..*pos + len]).map_err(|_| "invalid UTF-8")?;
    *pos += len;
    Ok(text)
}

fn lan_idle_timeout_for_keep_alive(keep_alive_secs: u16) -> Duration {
    if keep_alive_secs == 0 {
        return LAN_DEFAULT_IDLE_TIMEOUT;
    }
    // MQTT 3.1.1 §3.1.2.10 specifies 1.5x Keep Alive, clamped to avoid DoS pinning.
    let secs = (u64::from(keep_alive_secs).saturating_mul(3) / 2).clamp(
        LAN_MIN_IDLE_TIMEOUT.as_secs(),
        LAN_MAX_IDLE_TIMEOUT.as_secs(),
    );
    Duration::from_secs(secs)
}

fn validate_connect_packet(
    body: &[u8],
    admission: &PeerAdmission,
    health_topic: &str,
) -> Result<(u16, String), &'static str> {
    let mut pos = 0;
    let _proto = read_mqtt_str(body, &mut pos)?;
    if body.len().saturating_sub(pos) < 4 {
        return Err("truncated CONNECT variable header");
    }
    let _level = body[pos];
    let flags = body[pos + 1];
    let keep_alive = u16::from_be_bytes([body[pos + 2], body[pos + 3]]);
    pos += 4; // level + flags + keep_alive(2)
    let client_id = read_mqtt_str(body, &mut pos)?;
    if !matches!(admission, PeerAdmission::LocalProbe) {
        // Note: LAN peers (e.g. stock HL202 firmware) may send clean_session=0.
        // We accept it here and force clean_session=1 when forwarding to rumqttd so
        // arbitrary client_ids cannot fill rumqttd's Graveyard (OOM) or resume
        // another sub-ONU's subscriptions.
        if client_id.len() > MAX_LAN_CLIENT_ID_BYTES {
            return Err("oversized LAN MQTT client_id");
        }
        if client_id.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("invalid control character in LAN MQTT client_id");
        }
        if client_id
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("fttr-"))
        {
            return Err("disallowed reserved LAN MQTT client_id prefix");
        }
    }
    if (flags & 0x04) != 0 {
        if (flags & 0x20) != 0 {
            return Err("disallowed LAN MQTT Will Retain flag");
        }
        if matches!(admission, PeerAdmission::OnboardingCandidate { .. }) {
            return Err("disallowed LAN MQTT Last Will for unverified onboarding peer");
        }
        let will_topic = read_mqtt_str(body, &mut pos)?;
        if !lan_publish_allowed(will_topic, admission, health_topic) {
            return Err("disallowed LAN MQTT Last Will topic");
        }
    }
    Ok((keep_alive, client_id.to_owned()))
}

static ONBOARDING_CLIENT_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_onboarding_client_id(bound_mac: &str) -> String {
    let seq = ONBOARDING_CLIENT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("fttr-ob-{bound_mac}-{seq}")
}

fn encode_mqtt_frame(byte1: u8, body: &[u8]) -> Result<Vec<u8>, &'static str> {
    if body.len() > MAX_CONTROL_PACKET_BYTES || body.len() > MAX_REMAINING_BYTES {
        return Err("oversized MQTT control packet");
    }
    let mut out = Vec::with_capacity(1 + 4 + body.len());
    out.push(byte1);
    let mut rem = body.len();
    loop {
        let mut byte = (rem % 128) as u8;
        rem /= 128;
        if rem > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if rem == 0 {
            break;
        }
    }
    out.extend_from_slice(body);
    Ok(out)
}

fn rewrite_connect_frame(
    frame: &[u8],
    fixed_header_len: usize,
    new_client_id: Option<&str>,
    force_clean_session: bool,
) -> Result<Option<Vec<u8>>, &'static str> {
    if fixed_header_len == 0 || frame.len() < fixed_header_len {
        return Err("malformed CONNECT frame");
    }
    let body = &frame[fixed_header_len..];
    let mut pos = 0;
    let _proto = read_mqtt_str(body, &mut pos)?;
    if body.len().saturating_sub(pos) < 4 {
        return Err("truncated CONNECT variable header");
    }
    let flags_pos = pos + 1;
    let needs_clean_session = force_clean_session && (body[flags_pos] & 0x02) == 0;
    let Some(new_client_id) = new_client_id else {
        if !needs_clean_session {
            return Ok(None);
        }
        let mut out = frame.to_vec();
        out[fixed_header_len + flags_pos] |= 0x02;
        return Ok(Some(out));
    };

    pos += 4;
    let cid_start = pos;
    let _old_cid = read_mqtt_str(body, &mut pos)?;
    let cid_end = pos;

    let new_cid_len =
        u16::try_from(new_client_id.len()).map_err(|_| "oversized isolated MQTT client_id")?;
    let new_body_len = cid_start + 2 + new_client_id.len() + (body.len() - cid_end);
    if new_body_len > MAX_CONTROL_PACKET_BYTES || new_body_len > MAX_REMAINING_BYTES {
        return Err("oversized CONNECT");
    }

    let mut new_body = Vec::with_capacity(new_body_len);
    new_body.extend_from_slice(&body[..cid_start]);
    if needs_clean_session {
        new_body[flags_pos] |= 0x02;
    }
    new_body.extend_from_slice(&new_cid_len.to_be_bytes());
    new_body.extend_from_slice(new_client_id.as_bytes());
    new_body.extend_from_slice(&body[cid_end..]);
    encode_mqtt_frame(frame[0], &new_body).map(Some)
}

#[cfg(test)]
fn rewrite_connect_client_id(
    frame: &[u8],
    fixed_header_len: usize,
    new_client_id: &str,
) -> Result<Vec<u8>, &'static str> {
    Ok(
        rewrite_connect_frame(frame, fixed_header_len, Some(new_client_id), false)?
            .unwrap_or_else(|| frame.to_vec()),
    )
}

fn sanitize_subscribe_packet(
    body: &[u8],
    admission: &PeerAdmission,
) -> Result<Option<Vec<u8>>, &'static str> {
    if body.len() < 2 {
        return Err("truncated SUBSCRIBE packet identifier");
    }
    let mut pos = 2;
    let mut filters = Vec::new();
    let mut has_allowed = false;
    let mut has_cmd_all = false;
    let mut has_other_disallowed = false;
    while pos < body.len() {
        let filter = read_mqtt_str(body, &mut pos)?;
        if pos >= body.len() {
            return Err("truncated SUBSCRIBE QoS byte");
        }
        let qos = body[pos];
        if qos > 2 {
            return Err("invalid SUBSCRIBE QoS");
        }
        pos += 1;
        if lan_subscribe_allowed(filter, admission) {
            has_allowed = true;
        } else if filter == "/fttr/subdev/cmd/all" {
            has_cmd_all = true;
        } else {
            has_other_disallowed = true;
        }
        filters.push((filter, qos));
    }
    if filters.is_empty() {
        return Err("empty SUBSCRIBE payload");
    }
    if !has_cmd_all && !has_other_disallowed {
        return Ok(None);
    }
    if let PeerAdmission::OnboardingCandidate { bound_mac, .. } = admission {
        // Stock HL202 firmware batches `/fttr/subdev/cmd/all` with its own MAC
        // topics in a single SUBSCRIBE frame. Rewrite `/fttr/subdev/cmd/all` to
        // an isolated unrouted noop topic so SUBACK length matches without
        // exposing broadcast commands to an unverified peer.
        if !has_other_disallowed && has_allowed && has_cmd_all {
            let isolated_noop = format!("/fttr/subdev/unverified/{bound_mac}/noop");
            let mut new_body = Vec::with_capacity(body.len() + 32);
            new_body.extend_from_slice(&body[..2]);
            for (filter, qos) in filters {
                let target = if filter == "/fttr/subdev/cmd/all" {
                    isolated_noop.as_str()
                } else {
                    filter
                };
                let len = u16::try_from(target.len())
                    .map_err(|_| "oversized isolated SUBSCRIBE topic")?;
                new_body.extend_from_slice(&len.to_be_bytes());
                new_body.extend_from_slice(target.as_bytes());
                new_body.push(qos);
            }
            return encode_mqtt_frame(0x82, &new_body).map(Some);
        }
    }
    Err("disallowed LAN MQTT subscription topic")
}

async fn read_into_buf(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    buf: &mut Vec<u8>,
    needed: usize,
    deadline: Option<tokio::time::Instant>,
) -> Result<bool, &'static str> {
    let mut tmp = [0u8; 4096];
    while buf.len() < needed {
        let read_fut = reader.read(&mut tmp);
        let n = match deadline {
            Some(at) => tokio::time::timeout_at(at, read_fut)
                .await
                .map_err(|_| "LAN MQTT read timeout")?
                .map_err(|_| "LAN MQTT read error")?,
            None => read_fut.await.map_err(|_| "LAN MQTT read error")?,
        };
        if n == 0 {
            return Ok(false);
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(true)
}

async fn read_fixed_header(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    buf: &mut Vec<u8>,
    first_byte_deadline: Option<tokio::time::Instant>,
    frame_timeout: Duration,
) -> Result<Option<FixedHeader>, &'static str> {
    if buf.is_empty() && !read_into_buf(reader, buf, 1, first_byte_deadline).await? {
        return Ok(None);
    }
    // Once the first byte of a packet arrives, bound the remaining header bytes tightly
    // so half-frame trickling cannot pin a connection slot past frame_timeout.
    let hdr_deadline = Some(match first_byte_deadline {
        Some(at) => at.min(tokio::time::Instant::now() + frame_timeout),
        None => tokio::time::Instant::now() + frame_timeout,
    });
    let byte1 = buf[0];
    let mut remaining_len = 0usize;
    let mut shift = 0usize;
    let mut len_len = 0usize;
    loop {
        len_len += 1;
        if !read_into_buf(reader, buf, 1 + len_len, hdr_deadline).await? {
            return Err("unexpected EOF in MQTT fixed header");
        }
        let byte = buf[len_len];
        remaining_len |= ((byte & 0x7f) as usize) << shift;
        if (byte & 0x80) == 0 {
            break;
        }
        if len_len == 4 {
            return Err("malformed MQTT remaining length");
        }
        shift += 7;
    }
    if remaining_len > MAX_REMAINING_BYTES {
        return Err("MQTT packet exceeds maximum remaining length");
    }
    Ok(Some(FixedHeader::new(byte1, len_len, remaining_len)))
}

async fn write_all_deadline(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    data: &[u8],
    deadline: tokio::time::Instant,
) -> Result<(), &'static str> {
    tokio::time::timeout_at(deadline, writer.write_all(data))
        .await
        .map_err(|_| "LAN MQTT upstream write timeout")?
        .map_err(|_| "LAN MQTT upstream write error")
}

type RevalidateFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = PeerAdmission> + Send>> + Send + Sync>;
type PromoteFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

struct ProxyConfig {
    connect_timeout: Duration,
    onboarding_verify_timeout: Duration,
    frame_timeout: Duration,
    revalidate_interval: Duration,
    log_limiter: Arc<GuardLogLimiter>,
    revalidate: Option<RevalidateFn>,
    promote_verified: Option<PromoteFn>,
    peer_guard: Option<Arc<PeerConnectionGuard>>,
}

async fn proxy_lan_connection(
    client: TokioTcpStream,
    backend_addr: SocketAddr,
    admission: PeerAdmission,
    peer_addr: SocketAddr,
    health_topic: String,
    config: ProxyConfig,
) {
    let _ = client.set_nodelay(true);
    let Ok(Ok(upstream)) = tokio::time::timeout(
        config.connect_timeout,
        TokioTcpStream::connect(backend_addr),
    )
    .await
    else {
        return;
    };
    let _ = upstream.set_nodelay(true);
    let (mut client_rx, mut client_tx) = client.into_split();
    let (mut upstream_rx, mut upstream_tx) = upstream.into_split();

    let verified_flag = Arc::new(AtomicBool::new(matches!(
        admission,
        PeerAdmission::SubOnu { .. }
    )));
    let session_identity = match &admission {
        PeerAdmission::SubOnu { bound_mac, serial }
        | PeerAdmission::OnboardingCandidate { bound_mac, serial } => {
            Some((bound_mac.clone(), serial.clone()))
        }
        _ => None,
    };

    let server_to_client = async move {
        let _ = tokio::io::copy(&mut upstream_rx, &mut client_tx).await;
        let _ = client_tx.shutdown().await;
    };

    let reval_flag = Arc::clone(&verified_flag);
    let reval_limiter = Arc::clone(&config.log_limiter);
    let reval_fn = config.revalidate;
    let reval_interval = config.revalidate_interval;
    let reval_guard = config.peer_guard.clone();
    let session_revalidator = async move {
        let (Some((expected_mac, expected_serial)), Some(check)) = (session_identity, reval_fn)
        else {
            std::future::pending::<()>().await;
            return;
        };
        let mut ticker = tokio::time::interval(reval_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // Skip immediate first tick right after accept.
        loop {
            ticker.tick().await;
            let already_verified = reval_flag.load(Ordering::Acquire);
            let current = check().await;
            let (valid, now_verified) =
                is_session_still_valid(&expected_mac, &expected_serial, already_verified, &current);
            if !valid {
                reval_limiter.log(
                    peer_addr,
                    "revoked",
                    match current {
                        PeerAdmission::Denied(reason) => reason,
                        _ => "peer identity changed during active session",
                    },
                );
                break;
            }
            if now_verified && !already_verified {
                reval_flag.store(true, Ordering::Release);
                if let Some(guard) = &reval_guard {
                    guard.release_onboarding();
                }
            }
        }
    };

    let client_limiter = Arc::clone(&config.log_limiter);
    let client_flag = Arc::clone(&verified_flag);
    let promote_verified = config.promote_verified;
    let client_guard = config.peer_guard;
    let connect_timeout = config.connect_timeout;
    let onboarding_verify_timeout = config.onboarding_verify_timeout;
    let frame_timeout = config.frame_timeout;
    let mut admission = admission;
    let client_to_server = async move {
        let mut buf = Vec::with_capacity(4096);
        let mut connected = false;
        let now = tokio::time::Instant::now();
        let connect_deadline = now + connect_timeout;
        let onboarding_deadline = matches!(admission, PeerAdmission::OnboardingCandidate { .. })
            .then_some(now + onboarding_verify_timeout);
        let mut pending_client_id: Option<String> = None;
        let mut idle_timeout = LAN_DEFAULT_IDLE_TIMEOUT;
        let mut stream_chunk = [0u8; 8192];

        loop {
            if client_flag.load(Ordering::Acquire) {
                if let PeerAdmission::OnboardingCandidate { bound_mac, serial } = &admission {
                    if let (Some(guard), Some(cid)) = (&client_guard, pending_client_id.take()) {
                        if let Err(reason) = guard.claim_client_id(&cid) {
                            client_limiter.log(peer_addr, "blocked", reason);
                            break;
                        }
                    }
                    admission = PeerAdmission::SubOnu {
                        bound_mac: bound_mac.clone(),
                        serial: serial.clone(),
                    };
                }
            }
            let active_onboarding_deadline =
                if matches!(admission, PeerAdmission::OnboardingCandidate { .. }) {
                    onboarding_deadline
                } else {
                    None
                };
            if let Some(ob_dl) = active_onboarding_deadline {
                if tokio::time::Instant::now() >= ob_dl {
                    client_limiter.log(peer_addr, "closed", "onboarding verification timed out");
                    break;
                }
            }
            let first_byte_deadline = if connected {
                let idle_dl = tokio::time::Instant::now() + idle_timeout;
                Some(match active_onboarding_deadline {
                    Some(ob_dl) => idle_dl.min(ob_dl),
                    None => idle_dl,
                })
            } else {
                Some(match active_onboarding_deadline {
                    Some(ob_dl) => connect_deadline.min(ob_dl),
                    None => connect_deadline,
                })
            };
            let header = match read_fixed_header(
                &mut client_rx,
                &mut buf,
                first_byte_deadline,
                frame_timeout,
            )
            .await
            {
                Ok(Some(header)) => header,
                Ok(None) => break,
                Err(reason) => {
                    if buf.is_empty()
                        && active_onboarding_deadline.is_some()
                        && client_flag.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    let msg = if active_onboarding_deadline
                        .is_some_and(|ob_dl| tokio::time::Instant::now() >= ob_dl)
                    {
                        "onboarding verification timed out"
                    } else {
                        reason
                    };
                    client_limiter.log(peer_addr, "closed", msg);
                    break;
                }
            };
            // Sync asynchronous promotion if revalidator observed verified status.
            if client_flag.load(Ordering::Acquire) {
                if let PeerAdmission::OnboardingCandidate { bound_mac, serial } = &admission {
                    if let (Some(guard), Some(cid)) = (&client_guard, pending_client_id.take()) {
                        if let Err(reason) = guard.claim_client_id(&cid) {
                            client_limiter.log(peer_addr, "blocked", reason);
                            break;
                        }
                    }
                    admission = PeerAdmission::SubOnu {
                        bound_mac: bound_mac.clone(),
                        serial: serial.clone(),
                    };
                }
            }
            let active_onboarding_deadline =
                if matches!(admission, PeerAdmission::OnboardingCandidate { .. }) {
                    onboarding_deadline
                } else {
                    None
                };
            if let Some(ob_dl) = active_onboarding_deadline {
                if tokio::time::Instant::now() >= ob_dl {
                    client_limiter.log(peer_addr, "closed", "onboarding verification timed out");
                    break;
                }
            }
            let Ok(packet_type) = header.packet_type() else {
                client_limiter.log(peer_addr, "closed", "invalid packet type");
                break;
            };
            if !connected && packet_type != PacketType::Connect {
                client_limiter.log(peer_addr, "closed", "expected CONNECT first");
                break;
            }
            if connected && packet_type == PacketType::Connect {
                client_limiter.log(peer_addr, "closed", "duplicate CONNECT");
                break;
            }

            // Single absolute deadline covering the ENTIRE frame (read + upstream write)
            // so per-chunk trickling can never extend a PUBLISH indefinitely.
            let base_frame_deadline = if connected {
                tokio::time::Instant::now() + frame_timeout
            } else {
                connect_deadline
            };
            let frame_deadline = match active_onboarding_deadline {
                Some(ob_dl) => base_frame_deadline.min(ob_dl),
                None => base_frame_deadline,
            };
            let frame_len = header.frame_length();
            match packet_type {
                PacketType::Connect => {
                    if header.remaining_len > MAX_CONTROL_PACKET_BYTES {
                        client_limiter.log(peer_addr, "closed", "oversized CONNECT");
                        break;
                    }
                    if !matches!(
                        read_into_buf(&mut client_rx, &mut buf, frame_len, Some(frame_deadline))
                            .await,
                        Ok(true)
                    ) {
                        break;
                    }
                    let body = &buf[header.fixed_header_len..frame_len];
                    let (keep_alive, client_id) =
                        match validate_connect_packet(body, &admission, &health_topic) {
                            Ok(parsed) => parsed,
                            Err(reason) => {
                                client_limiter.log(peer_addr, "blocked", reason);
                                break;
                            }
                        };
                    if let Some(guard) = &client_guard {
                        if matches!(admission, PeerAdmission::OnboardingCandidate { .. }) {
                            // Unverified onboarding candidates must not reserve a client_id
                            // slot before proving HL202 identity, otherwise a spoofed LAN
                            // peer could squat the real sub-ONU's client_id.
                            match guard.is_client_id_claimed_by_other(&client_id) {
                                Ok(true) => {
                                    client_limiter.log(
                                        peer_addr,
                                        "blocked",
                                        "MQTT client_id already claimed by another sub-ONU",
                                    );
                                    break;
                                }
                                Ok(false) => {
                                    pending_client_id = Some(client_id);
                                }
                                Err(reason) => {
                                    client_limiter.log(peer_addr, "blocked", reason);
                                    break;
                                }
                            }
                        } else if let Err(reason) = guard.claim_client_id(&client_id) {
                            client_limiter.log(peer_addr, "blocked", reason);
                            break;
                        }
                    }
                    let isolated_id =
                        if let PeerAdmission::OnboardingCandidate { bound_mac, .. } = &admission {
                            // Isolate unverified onboarding connections under an unforgeable
                            // ephemeral client_id in rumqttd so an unverified peer can never
                            // collide with or kick a cold-start or reconnecting sub-ONU.
                            Some(next_onboarding_client_id(bound_mac))
                        } else {
                            None
                        };
                    let force_clean_session = !matches!(admission, PeerAdmission::LocalProbe);
                    let rewritten_connect = match rewrite_connect_frame(
                        &buf[..frame_len],
                        header.fixed_header_len,
                        isolated_id.as_deref(),
                        force_clean_session,
                    ) {
                        Ok(frame) => frame,
                        Err(reason) => {
                            client_limiter.log(peer_addr, "blocked", reason);
                            break;
                        }
                    };
                    let connect_wire = rewritten_connect.as_deref().unwrap_or(&buf[..frame_len]);
                    if write_all_deadline(&mut upstream_tx, connect_wire, frame_deadline)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    buf.drain(..frame_len);
                    connected = true;
                    idle_timeout = lan_idle_timeout_for_keep_alive(keep_alive);
                }
                PacketType::Publish => {
                    let retain = (header.byte1 & 0x01) != 0;
                    let qos = (header.byte1 >> 1) & 0x03;
                    if qos == 3 || header.remaining_len < 2 {
                        client_limiter.log(peer_addr, "closed", "malformed PUBLISH");
                        break;
                    }
                    let topic_len_end = header.fixed_header_len + 2;
                    if !matches!(
                        read_into_buf(
                            &mut client_rx,
                            &mut buf,
                            topic_len_end,
                            Some(frame_deadline)
                        )
                        .await,
                        Ok(true)
                    ) {
                        break;
                    }
                    let topic_len = u16::from_be_bytes([
                        buf[header.fixed_header_len],
                        buf[header.fixed_header_len + 1],
                    ]) as usize;
                    let min_remaining = 2 + topic_len + if qos > 0 { 2 } else { 0 };
                    if header.remaining_len < min_remaining {
                        client_limiter.log(peer_addr, "closed", "truncated PUBLISH topic");
                        break;
                    }
                    let topic_end = topic_len_end + topic_len;
                    if !matches!(
                        read_into_buf(&mut client_rx, &mut buf, topic_end, Some(frame_deadline))
                            .await,
                        Ok(true)
                    ) {
                        break;
                    }
                    let Ok(topic) = std::str::from_utf8(&buf[topic_len_end..topic_end]) else {
                        client_limiter.log(peer_addr, "closed", "non-UTF-8 PUBLISH topic");
                        break;
                    };
                    if !lan_publish_allowed(topic, &admission, &health_topic) {
                        client_limiter.log(
                            peer_addr,
                            "blocked",
                            &format!("disallowed PUBLISH to '{topic}'"),
                        );
                        break;
                    }
                    if retain {
                        // Stock HL202 publishes its legacy mesh inventory retained.
                        // Allow only that exact verified-sub-ONU topic and clear the
                        // retain bit so nothing is persisted in the local broker.
                        if matches!(admission, PeerAdmission::SubOnu { .. })
                            && topic == "lanhostmgr_ng/sub_devices"
                        {
                            buf[0] &= !0x01;
                        } else {
                            client_limiter.log(
                                peer_addr,
                                "blocked",
                                "disallowed RETAIN=1 on LAN PUBLISH",
                            );
                            break;
                        }
                    }

                    // Unverified onboarding candidates MUST prove their HL202 telemetry
                    // archive (`SN == serial && sn == bound_mac`) BEFORE a single byte
                    // is forwarded to rumqttd, preventing bridged LAN clients from
                    // poisoning `registry.sources` / `automatic_target()`.
                    if let PeerAdmission::OnboardingCandidate { bound_mac, serial } = &admission {
                        if header.remaining_len > MAX_ONBOARDING_TELEMETRY_BYTES + 256 {
                            client_limiter.log(
                                peer_addr,
                                "blocked",
                                "oversized onboarding telemetry PUBLISH",
                            );
                            break;
                        }
                        if !matches!(
                            read_into_buf(
                                &mut client_rx,
                                &mut buf,
                                frame_len,
                                Some(frame_deadline)
                            )
                            .await,
                            Ok(true)
                        ) {
                            break;
                        }
                        let payload_start = topic_end + if qos > 0 { 2 } else { 0 };
                        if payload_start == frame_len && qos == 0 {
                            // Stock HL202 firmware may emit a 0-byte QoS 0 PUBLISH on
                            // fttr_data.tar.gz before sending the real archive. Drop it
                            // without forwarding or disconnecting so the real report can arrive.
                            buf.drain(..frame_len);
                            continue;
                        }
                        let payload_copy = buf[payload_start..frame_len].to_vec();
                        let mac_copy = bound_mac.clone();
                        let serial_copy = serial.clone();
                        let verified_ok = tokio::time::timeout_at(
                            frame_deadline,
                            tokio::task::spawn_blocking(move || {
                                verify_onboarding_telemetry(&payload_copy, &mac_copy, &serial_copy)
                            }),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or(false);
                        if !verified_ok {
                            client_limiter.log(
                                peer_addr,
                                "blocked",
                                "unverified peer failed HL202 onboarding telemetry check",
                            );
                            break;
                        }
                        let promoted = promote_verified
                            .as_ref()
                            .is_none_or(|promote| promote(serial, bound_mac));
                        if !promoted {
                            client_limiter.log(
                                peer_addr,
                                "blocked",
                                "onboarding peer could not be promoted to verified sub-ONU",
                            );
                            break;
                        }
                        if let (Some(guard), Some(cid)) = (&client_guard, pending_client_id.take())
                        {
                            if let Err(reason) = guard.claim_client_id(&cid) {
                                client_limiter.log(peer_addr, "blocked", reason);
                                break;
                            }
                        }
                        admission = PeerAdmission::SubOnu {
                            bound_mac: bound_mac.clone(),
                            serial: serial.clone(),
                        };
                        client_flag.store(true, Ordering::Release);
                        if let Some(guard) = &client_guard {
                            guard.release_onboarding();
                        }
                        if write_all_deadline(&mut upstream_tx, &buf[..frame_len], frame_deadline)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        buf.drain(..frame_len);
                        continue;
                    }

                    let in_buf = buf.len().min(frame_len);
                    if write_all_deadline(&mut upstream_tx, &buf[..in_buf], frame_deadline)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    buf.drain(..in_buf);
                    let mut left = frame_len - in_buf;
                    let mut io_failed = false;
                    while left > 0 {
                        let want = left.min(stream_chunk.len());
                        match tokio::time::timeout_at(
                            frame_deadline,
                            client_rx.read(&mut stream_chunk[..want]),
                        )
                        .await
                        {
                            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                                io_failed = true;
                                break;
                            }
                            Ok(Ok(n)) => {
                                if write_all_deadline(
                                    &mut upstream_tx,
                                    &stream_chunk[..n],
                                    frame_deadline,
                                )
                                .await
                                .is_err()
                                {
                                    io_failed = true;
                                    break;
                                }
                                left -= n;
                            }
                        }
                    }
                    if io_failed {
                        break;
                    }
                }
                PacketType::Subscribe => {
                    if header.byte1 != 0x82
                        || header.remaining_len < 2
                        || header.remaining_len > MAX_CONTROL_PACKET_BYTES
                    {
                        client_limiter.log(peer_addr, "closed", "invalid SUBSCRIBE");
                        break;
                    }
                    if !matches!(
                        read_into_buf(&mut client_rx, &mut buf, frame_len, Some(frame_deadline))
                            .await,
                        Ok(true)
                    ) {
                        break;
                    }
                    let body = &buf[header.fixed_header_len..frame_len];
                    let rewritten_sub = match sanitize_subscribe_packet(body, &admission) {
                        Ok(frame) => frame,
                        Err(reason) => {
                            client_limiter.log(peer_addr, "blocked", reason);
                            break;
                        }
                    };
                    let sub_wire = rewritten_sub.as_deref().unwrap_or(&buf[..frame_len]);
                    if write_all_deadline(&mut upstream_tx, sub_wire, frame_deadline)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    buf.drain(..frame_len);
                }
                PacketType::Unsubscribe => {
                    if header.byte1 != 0xA2
                        || header.remaining_len < 2
                        || header.remaining_len > MAX_CONTROL_PACKET_BYTES
                    {
                        break;
                    }
                    if !matches!(
                        read_into_buf(&mut client_rx, &mut buf, frame_len, Some(frame_deadline))
                            .await,
                        Ok(true)
                    ) {
                        break;
                    }
                    if write_all_deadline(&mut upstream_tx, &buf[..frame_len], frame_deadline)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    buf.drain(..frame_len);
                }
                PacketType::PubAck
                | PacketType::PubRec
                | PacketType::PubRel
                | PacketType::PubComp => {
                    if header.remaining_len != 2 {
                        break;
                    }
                    if !matches!(
                        read_into_buf(&mut client_rx, &mut buf, frame_len, Some(frame_deadline))
                            .await,
                        Ok(true)
                    ) {
                        break;
                    }
                    if write_all_deadline(&mut upstream_tx, &buf[..frame_len], frame_deadline)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    buf.drain(..frame_len);
                }
                PacketType::PingReq | PacketType::Disconnect => {
                    if header.remaining_len != 0 {
                        break;
                    }
                    if !matches!(
                        read_into_buf(&mut client_rx, &mut buf, frame_len, Some(frame_deadline))
                            .await,
                        Ok(true)
                    ) {
                        break;
                    }
                    if write_all_deadline(&mut upstream_tx, &buf[..frame_len], frame_deadline)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    buf.drain(..frame_len);
                    if packet_type == PacketType::Disconnect {
                        break;
                    }
                }
                _ => {
                    client_limiter.log(
                        peer_addr,
                        "closed",
                        &format!("unexpected client packet {packet_type:?}"),
                    );
                    break;
                }
            }
        }
        let _ = upstream_tx.shutdown().await;
    };

    tokio::select! {
        _ = client_to_server => {}
        _ = server_to_client => {}
        _ = session_revalidator => {}
    }
}

fn spawn_lan_guard(
    listener: TcpListener,
    listen_addr: SocketAddr,
    backend_addr: SocketAddr,
) -> Result<tokio::task::JoinHandle<Result<(), String>>, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("LAN MQTT guard nonblocking setup for {listen_addr}: {e}"))?;
    let listener = TokioTcpListener::from_std(listener)
        .map_err(|e| format!("LAN MQTT guard listener for {listen_addr}: {e}"))?;
    let listen_ip = match listen_addr {
        SocketAddr::V4(v4) => *v4.ip(),
        SocketAddr::V6(_) => return Err("LAN MQTT guard requires IPv4 listener".into()),
    };
    let listen_iface = Arc::new(Mutex::new(interface_for_ipv4(listen_ip)));
    let health_topic = format!("/fttr/health/{}", std::process::id());
    let lan_permits = Arc::new(Semaphore::new(MAX_LAN_CONNECTIONS));
    let probe_permits = Arc::new(Semaphore::new(MAX_LOCAL_PROBE_CONNECTIONS));
    let arp_permits = Arc::new(Semaphore::new(MAX_PENDING_ARP_ADMISSIONS));
    let peer_tracker = Arc::new(PeerConnectionTracker::default_tracker());
    let log_limiter = Arc::new(GuardLogLimiter::default_limiter());
    let promote_fn: PromoteFn = Arc::new(|serial: &str, mac: &str| {
        let (promoted, changed) = crate::mqtt_identity::shared()
            .lock()
            .map(|mut reg| {
                let before = reg.verified_reports_snapshot();
                let ok = reg.promote_onboarding_verified(serial, mac, unix_now_secs());
                let changed = reg.verified_reports_snapshot() != before;
                (ok, changed)
            })
            .unwrap_or((false, false));
        if changed {
            tokio::task::spawn_blocking(crate::mqtt_identity::persist_verified_reports_from_shared);
        }
        promoted
    });

    Ok(tokio::spawn(async move {
        loop {
            let (stream, peer_addr) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    if is_fatal_accept_error(&error) {
                        return Err(format!(
                            "LAN MQTT guard accept failed permanently on {listen_addr}: {error}"
                        ));
                    }
                    log_limiter.log(
                        listen_addr,
                        "accept-error",
                        &format!("transient accept error: {error}"),
                    );
                    tokio::time::sleep(LAN_ACCEPT_ERROR_BACKOFF).await;
                    continue;
                }
            };
            let peer_ip = match peer_addr {
                SocketAddr::V4(v4) => *v4.ip(),
                SocketAddr::V6(_) => continue,
            };

            // Handle LocalProbe on a dedicated permit pool with zero blocking ARP I/O
            // so remote LAN floods can never starve fttrd's own health probe.
            if peer_ip == listen_ip || peer_ip.is_loopback() {
                let Ok(permit) = probe_permits.clone().try_acquire_owned() else {
                    log_limiter.log(
                        peer_addr,
                        "rejected",
                        "local probe connection limit reached",
                    );
                    continue;
                };
                let health_topic = health_topic.clone();
                let limiter = Arc::clone(&log_limiter);
                tokio::spawn(async move {
                    let _permit = permit;
                    proxy_lan_connection(
                        stream,
                        backend_addr,
                        PeerAdmission::LocalProbe,
                        peer_addr,
                        health_topic,
                        ProxyConfig {
                            connect_timeout: LAN_CONNECT_TIMEOUT,
                            onboarding_verify_timeout: LAN_ONBOARDING_VERIFY_TIMEOUT,
                            frame_timeout: LAN_FRAME_IO_TIMEOUT,
                            revalidate_interval: LAN_REVALIDATE_INTERVAL,
                            log_limiter: limiter,
                            revalidate: None,
                            promote_verified: None,
                            peer_guard: None,
                        },
                    )
                    .await;
                });
                continue;
            }

            if !peer_tracker.has_ip_capacity(peer_ip) {
                log_limiter.log(
                    peer_addr,
                    "rejected",
                    "per-IP LAN MQTT connection limit reached",
                );
                continue;
            }
            let pending_arp_guard = match peer_tracker.try_acquire_pending_arp(peer_ip) {
                Ok(guard) => guard,
                Err(reason) => {
                    log_limiter.log(peer_addr, "rejected", reason);
                    continue;
                }
            };
            let Ok(arp_permit) = arp_permits.clone().try_acquire_owned() else {
                drop(pending_arp_guard);
                log_limiter.log(peer_addr, "rejected", "admission queue full");
                continue;
            };

            let lan_permits = Arc::clone(&lan_permits);
            let peer_tracker = Arc::clone(&peer_tracker);
            let log_limiter = Arc::clone(&log_limiter);
            let health_topic = health_topic.clone();
            let allowed_iface = Arc::clone(&listen_iface);
            let promote_fn = Arc::clone(&promote_fn);
            tokio::spawn(async move {
                let admission =
                    admit_lan_peer_async(peer_ip, listen_ip, Arc::clone(&allowed_iface)).await;
                drop(arp_permit);
                drop(pending_arp_guard);
                if let PeerAdmission::Denied(reason) = admission {
                    log_limiter.log(peer_addr, "rejected", reason);
                    return;
                }
                let Ok(permit) = lan_permits.try_acquire_owned() else {
                    log_limiter.log(peer_addr, "rejected", "LAN MQTT connection limit reached");
                    return;
                };
                let peer_guard = match peer_tracker.try_acquire(peer_ip, &admission) {
                    Ok(guard) => Arc::new(guard),
                    Err(reason) => {
                        log_limiter.log(peer_addr, "rejected", reason);
                        return;
                    }
                };
                let revalidate: RevalidateFn = Arc::new(move || {
                    let iface = Arc::clone(&allowed_iface);
                    Box::pin(async move { admit_lan_peer_async(peer_ip, listen_ip, iface).await })
                });
                let _permit = permit;
                proxy_lan_connection(
                    stream,
                    backend_addr,
                    admission,
                    peer_addr,
                    health_topic,
                    ProxyConfig {
                        connect_timeout: LAN_CONNECT_TIMEOUT,
                        onboarding_verify_timeout: LAN_ONBOARDING_VERIFY_TIMEOUT,
                        frame_timeout: LAN_FRAME_IO_TIMEOUT,
                        revalidate_interval: LAN_REVALIDATE_INTERVAL,
                        log_limiter,
                        revalidate: Some(revalidate),
                        promote_verified: Some(promote_fn),
                        peer_guard: Some(peer_guard),
                    },
                )
                .await;
            });
        }
    }))
}

impl EmbeddedBroker {
    #[cfg(test)]
    pub(crate) fn inject_finished_thread(&mut self) {
        // Used only inside a reaped lifecycle child. Its real broker threads
        // remain process-owned and are reclaimed by the expected fatal exit.
        self.handle = Some(thread::spawn(|| {
            Err("injected runtime broker failure".into())
        }));
    }

    /// Fixture callers may choose isolated ports/loopback aliases. Production
    /// must pass only `lan_addresses`. No caller may treat a failure as fallback.
    pub async fn start(listen_addrs: &[SocketAddr]) -> Result<Self, String> {
        Self::start_with(listen_addrs, |config| {
            let mut broker = rumqttd::Broker::new(config);
            broker.start().map_err(|e| format!("rumqttd start: {e:?}"))
        })
        .await
    }

    async fn start_with(
        listen_addrs: &[SocketAddr],
        run: impl FnOnce(rumqttd::Config) -> Result<(), String> + Send + 'static,
    ) -> Result<Self, String> {
        let mut addresses = listen_addrs.to_vec();
        // Always order loopback listeners first so addresses[0] is loopback even
        // when the LAN IPv4 is in 10.0.0.0/8 (which numerically sorts before 127.0.0.1).
        addresses.sort_unstable_by_key(|a| (!a.ip().is_loopback(), *a));
        addresses.dedup();
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|a| !a.is_ipv4() || a.ip().is_unspecified() || a.port() == 0)
        {
            return Err("MQTT requires explicit IPv4 listeners and nonzero ports".into());
        }
        let (broker_addrs, lan_addrs): (Vec<SocketAddr>, Vec<SocketAddr>) = addresses
            .iter()
            .copied()
            .partition(|a| a.ip().is_loopback());
        if broker_addrs.is_empty() {
            return Err("MQTT requires a loopback listener alongside any LAN listener".into());
        }
        // Hold every preflight bind together, so a conflict starts no threads.
        let broker_reservations = broker_addrs
            .iter()
            .map(|a| {
                TcpListener::bind(a).map_err(|e| format!("MQTT listener {a} unavailable: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let lan_listeners = lan_addrs
            .iter()
            .map(|a| {
                TcpListener::bind(a)
                    .map(|l| (*a, l))
                    .map_err(|e| format!("MQTT listener {a} unavailable: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let config = configuration(&broker_addrs);
        drop(broker_reservations);
        let handle = thread::Builder::new()
            .name("fttr-rumqttd".into())
            .spawn(move || run(config))
            .map_err(|e| format!("spawn MQTT broker: {e}"))?;
        let backend_addr = broker_addrs[0];
        let mut guard_handles = Vec::with_capacity(lan_listeners.len());
        for (listen_addr, listener) in lan_listeners {
            guard_handles.push(spawn_lan_guard(listener, listen_addr, backend_addr)?);
        }
        let mut broker = Self {
            handle: Some(handle),
            guard_handles,
            addresses,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            broker.check_thread().unwrap_or_else(|e| fatal(&e));
            let attempt = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(500));
            if attempt.is_zero() {
                fatal("startup readiness deadline exceeded");
            }
            match tokio::time::timeout(attempt, cross_listener_probe(&broker.addresses)).await {
                Ok(Ok(())) => break,
                _ if tokio::time::Instant::now() >= deadline => {
                    fatal("startup cross-listener readiness deadline exceeded")
                }
                _ => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        }
        broker.check_thread().unwrap_or_else(|e| fatal(&e));
        Ok(broker)
    }

    fn check_thread(&mut self) -> Result<(), String> {
        if self.guard_handles.iter().any(|guard| guard.is_finished()) {
            return Err("LAN MQTT guard task unexpectedly terminated".into());
        }
        match self.handle.as_ref() {
            Some(handle) if !handle.is_finished() => return Ok(()),
            None => return Err("broker thread already terminated".into()),
            _ => (),
        }
        match self.handle.take().unwrap().join() {
            Ok(Err(error)) => Err(error),
            Ok(Ok(())) => Err("broker thread unexpectedly returned".into()),
            Err(_) => Err("broker thread panicked".into()),
        }
    }

    /// A fresh exchange checks all listeners share the router. Thread liveness
    /// alone misses an individual listener failure in pinned Broker::start.
    pub async fn check_health(&mut self) -> Result<(), String> {
        self.check_thread()?;
        tokio::time::timeout(
            Duration::from_secs(2),
            cross_listener_probe(&self.addresses),
        )
        .await
        .map_err(|_| "MQTT cross-listener health deadline exceeded".to_string())??;
        self.check_thread()
    }
}

fn probe_client(addr: SocketAddr, id: &str) -> (AsyncClient, rumqttc::EventLoop) {
    AsyncClient::new(crate::mqtt::session::options(addr, id), 1)
}

async fn cross_listener_probe(addresses: &[SocketAddr]) -> Result<(), String> {
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos()
    );
    // Health traffic never reaches gateway command/report topics.
    // Reuse the process topic: generating a new topic per check would grow
    // rumqttd's topic registry even after subscribers disconnect.
    let topic = format!("/fttr/health/{}", std::process::id());
    // Checks are serialized by the broker owner. Stable IDs also reuse the
    // disconnected-client metrics; freshness belongs in the payload only.
    let (subscriber, mut receiving) = probe_client(addresses[0], "fttr-health-r");
    match receiving.poll().await.map_err(|e| e.to_string())? {
        Event::Incoming(Packet::ConnAck(_)) => (),
        _ => return Err("health subscriber missing CONNACK".into()),
    }
    subscriber
        .try_subscribe(&topic, QoS::AtMostOnce)
        .map_err(|e| e.to_string())?;
    let mut subscription = None;
    loop {
        match receiving.poll().await.map_err(|e| e.to_string())? {
            Event::Outgoing(rumqttc::Outgoing::Subscribe(id)) => subscription = Some(id),
            Event::Incoming(Packet::SubAck(ack)) => {
                if subscription != Some(ack.pkid)
                    || ack.return_codes != [SubscribeReasonCode::Success(QoS::AtMostOnce)]
                {
                    return Err("health subscription rejected/mismatched".into());
                }
                break;
            }
            _ => (),
        }
    }
    for (i, addr) in addresses.iter().enumerate() {
        let (publisher, mut sending) = probe_client(*addr, &format!("fttr-health-w-{i}"));
        match sending.poll().await.map_err(|e| e.to_string())? {
            Event::Incoming(Packet::ConnAck(_)) => (),
            _ => return Err("health publisher missing CONNACK".into()),
        }
        let payload = format!("{i}:{nonce}");
        publisher
            .try_publish(&topic, QoS::AtMostOnce, false, payload.as_bytes())
            .map_err(|e| e.to_string())?;
        loop {
            if matches!(
                sending.poll().await.map_err(|e| e.to_string())?,
                Event::Outgoing(rumqttc::Outgoing::Publish(_))
            ) {
                break;
            }
        }
        loop {
            if let Event::Incoming(Packet::Publish(report)) =
                receiving.poll().await.map_err(|e| e.to_string())?
            {
                if !report.retain
                    && report.topic == topic
                    && report.payload.as_ref() == payload.as_bytes()
                {
                    break;
                }
                return Err("health nonce mismatch".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "reaped child helper for broker thread failure injection"]
    fn broker_failure_child() {
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let _ = crate::runtime::block_on(EmbeddedBroker::start_with(&[address], |_| {
            Err("injected broker thread failure".into())
        }));
        panic!("failed broker unexpectedly returned ready");
    }

    #[test]
    fn broker_lifecycle_start_thread_failure() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "broker::tests::broker_failure_child",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("injected broker thread failure"));
    }

    fn test_proxy_config(
        connect_timeout: Duration,
        frame_timeout: Duration,
        revalidate_interval: Duration,
        revalidate: Option<RevalidateFn>,
        promote_verified: Option<PromoteFn>,
    ) -> ProxyConfig {
        ProxyConfig {
            connect_timeout,
            onboarding_verify_timeout: LAN_ONBOARDING_VERIFY_TIMEOUT,
            frame_timeout,
            revalidate_interval,
            log_limiter: Arc::new(GuardLogLimiter::default_limiter()),
            revalidate,
            promote_verified,
            peer_guard: None,
        }
    }

    #[cfg(feature = "device-hl202")]
    fn hl202_telemetry_archive(members: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write as _;
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(u64::try_from(data.len()).unwrap());
            header.set_mode(0o600);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&builder.into_inner().unwrap()).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn lan_mqtt_policy_allows_subonu_and_blocks_lan_command_injection_and_eavesdropping() {
        let health = "/fttr/health/1234";
        let bound = PeerAdmission::SubOnu {
            bound_mac: "1A2B3C4DA111".into(),
            serial: "H3CT12345678".into(),
        };
        let onboarding = PeerAdmission::OnboardingCandidate {
            bound_mac: "1A2B3C4DA111".into(),
            serial: "H3CT12345678".into(),
        };

        // Real verified HL202 sub-ONU operations for its own MAC are permitted.
        assert!(lan_publish_allowed(
            "/fttr/maindev/data/1a:2b:3c:4d:a1:11/fttr_data.tar.gz",
            &bound,
            health
        ));
        assert!(lan_publish_allowed(
            "/fttr/maindev/data/1A2B3C4DA111",
            &bound,
            health
        ));
        assert!(lan_publish_allowed(
            "/fttr/subdev/exec/1A2B3C4DA111/resp",
            &bound,
            health
        ));
        assert!(lan_subscribe_allowed(
            "/fttr/subdev/exec/1A2B3C4DA111",
            &bound
        ));
        assert!(lan_subscribe_allowed(
            "/fttr/subdev/cmd/1a:2b:3c:4d:a1:11",
            &bound
        ));
        assert!(lan_subscribe_allowed("/fttr/subdev/cmd/all", &bound));

        // Unverified onboarding candidates have strictly narrower permissions:
        // no broadcast cmd/all subscription, no /resp publish, only exact fttr_data.tar.gz.
        assert!(lan_publish_allowed(
            "/fttr/maindev/data/1A2B3C4DA111/fttr_data.tar.gz",
            &onboarding,
            health
        ));
        assert!(!lan_publish_allowed(
            "/fttr/maindev/data/1A2B3C4DA111",
            &onboarding,
            health
        ));
        assert!(!lan_publish_allowed(
            "/fttr/subdev/exec/1A2B3C4DA111/resp",
            &onboarding,
            health
        ));
        assert!(!lan_subscribe_allowed("/fttr/subdev/cmd/all", &onboarding));
        assert!(lan_subscribe_allowed(
            "/fttr/subdev/exec/1A2B3C4DA111",
            &onboarding
        ));

        // Command injection from LAN is always blocked, even for own MAC.
        for forbidden_pub in [
            "/fttr/subdev/exec/1A2B3C4DA111",
            "/fttr/subdev/cmd/1A2B3C4DA111",
            "/fttr/subdev/cmd/all",
            "/fttr/subdev/exec/020000000099/resp",
            "/fttr/maindev/data/020000000099/fttr_data.tar.gz",
            "/fttr/maindev/data/../../bad",
            health,
            "arbitrary/topic",
        ] {
            assert!(
                !lan_publish_allowed(forbidden_pub, &bound, health),
                "unexpectedly allowed LAN publish to {forbidden_pub}"
            );
        }

        // Eavesdropping and cross-ONU subscriptions are always blocked.
        for forbidden_sub in [
            "#",
            "/fttr/#",
            "/fttr/maindev/data/#",
            "/fttr/subdev/exec/+/resp",
            "/fttr/subdev/exec/1A2B3C4DA111/resp",
            "/fttr/subdev/exec/020000000099",
            "/fttr/subdev/cmd/020000000099",
            "/fttr/health/#",
        ] {
            assert!(
                !lan_subscribe_allowed(forbidden_sub, &bound),
                "unexpectedly allowed LAN subscribe to {forbidden_sub}"
            );
        }

        // Local router health probe may publish only to its own health topic.
        assert!(lan_publish_allowed(
            health,
            &PeerAdmission::LocalProbe,
            health
        ));
        assert!(!lan_publish_allowed(
            "/fttr/subdev/exec/1A2B3C4DA111",
            &PeerAdmission::LocalProbe,
            health
        ));
    }

    /// Regression test for stock HL202 sub-ONUs losing their MQTT management
    /// session after a LAN MQTT guard rewrite. Stock firmware subscribes to
    /// `lanhostmgr_ng/main_devices` and publishes `lanhostmgr_ng/sub_devices`
    /// (legacy mesh inventory). If either is dropped from the guard allowlist,
    /// the broker rejects every CONNECT/SUBSCRIBE and the sub-ONU flaps between
    /// connect and disconnect -- observed as intermittent "network down"
    /// periods even though the optical link stays in O5.
    #[test]
    fn lan_mqtt_policy_keeps_stock_hl202_mesh_topics_for_bound_subonu() {
        let health = "/fttr/health/1234";
        let bound = PeerAdmission::SubOnu {
            bound_mac: "1A2B3C4DA111".into(),
            serial: "H3CT12345678".into(),
        };
        let onboarding = PeerAdmission::OnboardingCandidate {
            bound_mac: "1A2B3C4DA111".into(),
            serial: "H3CT12345678".into(),
        };

        // Stock HL202 mesh inventory: must stay allowed for a verified SubOnu.
        assert!(
            lan_subscribe_allowed("lanhostmgr_ng/main_devices", &bound),
            "stock HL202 mesh subscription must be allowed for a verified sub-ONU"
        );
        assert!(
            lan_publish_allowed("lanhostmgr_ng/sub_devices", &bound, health),
            "stock HL202 mesh inventory publish must be allowed for a verified sub-ONU"
        );

        // Wildcards / topic escapes must still be rejected even for a bound ONU.
        assert!(!lan_subscribe_allowed("lanhostmgr_ng/#", &bound));
        assert!(!lan_subscribe_allowed("lanhostmgr_ng/+", &bound));
        assert!(!lan_subscribe_allowed("lanhostmgr_ng/../main_devices", &bound));
        assert!(!lan_publish_allowed("lanhostmgr_ng/sub_devices/../x", &bound, health));

        // Unverified onboarding candidates must not use the legacy mesh topics.
        assert!(!lan_subscribe_allowed("lanhostmgr_ng/main_devices", &onboarding));
        assert!(!lan_publish_allowed("lanhostmgr_ng/sub_devices", &onboarding, health));

        // Other LAN peers must never be able to inject mesh inventory.
        assert!(!lan_subscribe_allowed(
            "lanhostmgr_ng/main_devices",
            &PeerAdmission::LocalProbe
        ));
        assert!(!lan_publish_allowed(
            "lanhostmgr_ng/sub_devices",
            &PeerAdmission::LocalProbe,
            health
        ));
        assert!(!lan_subscribe_allowed(
            "lanhostmgr_ng/main_devices",
            &PeerAdmission::Denied("test")
        ));
    }

    #[test]
    fn arp_parser_filters_device_column_and_ignores_incomplete_and_multicast_entries() {
        let arp = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.1.50     0x1         0x0         00:00:00:00:00:00     *        br-lan
192.168.1.51     0x1         0x2         01:00:5e:00:00:01     *        br-lan
192.168.1.52     0x1         0x2         1a:2b:3c:4d:a1:11     *        br-lan
192.168.1.53     0x1         0x2         aa:bb:cc:dd:ee:ff     *        wan
192.168.1.52     0x1         0x2         de:ad:be:ef:00:01     *        br-guest
";
        assert!(parse_arp_macs(arp, Ipv4Addr::new(192, 168, 1, 50), Some("br-lan")).is_empty());
        assert!(parse_arp_macs(arp, Ipv4Addr::new(192, 168, 1, 51), Some("br-lan")).is_empty());
        assert!(parse_arp_macs(arp, Ipv4Addr::new(192, 168, 1, 53), Some("br-lan")).is_empty());
        assert_eq!(
            parse_arp_macs(arp, Ipv4Addr::new(192, 168, 1, 52), Some("br-lan")),
            vec!["1A2B3C4DA111".to_string()]
        );
        assert_eq!(
            interface_for_ipv4(Ipv4Addr::LOCALHOST).as_deref(),
            Some("lo")
        );
    }

    #[test]
    fn lan_guard_proxy_allows_subonu_roundtrip_and_blocks_injected_commands_lwt_and_retain() {
        use rumqttc::{Connect, LastWill, Publish, Subscribe};

        let encode = |packet: Packet| -> Vec<u8> {
            let mut out = Vec::new();
            let mut buf = bytes::BytesMut::new();
            packet.write(&mut buf, usize::MAX).unwrap();
            out.extend_from_slice(&buf);
            out
        };

        crate::runtime::block_on(async {
            let backend = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend_addr = backend.local_addr().unwrap();
            let forwarded = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
            let forwarded_bg = forwarded.clone();
            let backend_task = tokio::spawn(async move {
                while let Ok((mut sock, _)) = backend.accept().await {
                    let forwarded = forwarded_bg.clone();
                    tokio::spawn(async move {
                        let mut tmp = [0u8; 4096];
                        let mut sent_connack = false;
                        while let Ok(n) = sock.read(&mut tmp).await {
                            if n == 0 {
                                break;
                            }
                            forwarded.lock().unwrap().push(tmp[..n].to_vec());
                            if !sent_connack {
                                sent_connack = true;
                                let _ = sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                            }
                        }
                    });
                }
            });

            let guard_listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let guard_addr = guard_listener.local_addr().unwrap();
            let guard_task = tokio::spawn(async move {
                while let Ok((stream, peer)) = guard_listener.accept().await {
                    let admission = PeerAdmission::SubOnu {
                        bound_mac: "1A2B3C4DA111".into(),
                        serial: "H3CT12345678".into(),
                    };
                    tokio::spawn(proxy_lan_connection(
                        stream,
                        backend_addr,
                        admission,
                        peer,
                        "/fttr/health/999".into(),
                        test_proxy_config(
                            LAN_CONNECT_TIMEOUT,
                            LAN_FRAME_IO_TIMEOUT,
                            LAN_REVALIDATE_INTERVAL,
                            None,
                            None,
                        ),
                    ));
                }
            });

            // 1. Valid HL202 sub-ONU: CONNECT -> SUBSCRIBE exec/MAC -> PUBLISH telemetry + resp.
            let mut ok_client = TokioTcpStream::connect(guard_addr).await.unwrap();
            ok_client
                .write_all(&encode(Packet::Connect(Connect::new("hl202-ok"))))
                .await
                .unwrap();
            let mut ack = [0u8; 4];
            tokio::time::timeout(Duration::from_secs(2), ok_client.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ack, [0x20, 0x02, 0x00, 0x00]);
            ok_client
                .write_all(&encode(Packet::Subscribe(Subscribe::new(
                    "/fttr/subdev/exec/1A2B3C4DA111",
                    QoS::AtMostOnce,
                ))))
                .await
                .unwrap();
            ok_client
                .write_all(&encode(Packet::Publish(Publish::new(
                    "/fttr/maindev/data/1A2B3C4DA111/fttr_data.tar.gz",
                    QoS::AtMostOnce,
                    b"telemetry".to_vec(),
                ))))
                .await
                .unwrap();
            ok_client
                .write_all(&encode(Packet::Publish(Publish::new(
                    "/fttr/subdev/exec/1A2B3C4DA111/resp",
                    QoS::AtMostOnce,
                    b"ok".to_vec(),
                ))))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            drop(ok_client);
            let passed = forwarded.lock().unwrap().concat();
            assert!(passed.windows(9).any(|w| w == b"telemetry"));
            assert!(passed.windows(2).any(|w| w == b"ok"));

            // 2. Attacker attempts to inject a command via PUBLISH -> dropped, never forwarded.
            forwarded.lock().unwrap().clear();
            let mut evil_pub = TokioTcpStream::connect(guard_addr).await.unwrap();
            evil_pub
                .write_all(&encode(Packet::Connect(Connect::new("lan-attacker"))))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), evil_pub.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            evil_pub
                .write_all(&encode(Packet::Publish(Publish::new(
                    "/fttr/subdev/exec/1A2B3C4DA111",
                    QoS::AtMostOnce,
                    b"INJECTED_SHELL_CMD".to_vec(),
                ))))
                .await
                .unwrap();
            let mut eof = [0u8; 1];
            let closed = tokio::time::timeout(Duration::from_secs(2), evil_pub.read(&mut eof))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));
            tokio::time::sleep(Duration::from_millis(50)).await;
            let evil_bytes = forwarded.lock().unwrap().concat();
            assert!(!evil_bytes.windows(18).any(|w| w == b"INJECTED_SHELL_CMD"));

            // 3. Attacker attempts LWT command injection on CONNECT -> dropped before upstream.
            forwarded.lock().unwrap().clear();
            let mut evil_lwt = TokioTcpStream::connect(guard_addr).await.unwrap();
            let mut conn = Connect::new("lwt-attacker");
            conn.last_will = Some(LastWill::new(
                "/fttr/subdev/exec/1A2B3C4DA111",
                "LWT_CMD",
                QoS::AtMostOnce,
                false,
            ));
            evil_lwt
                .write_all(&encode(Packet::Connect(conn)))
                .await
                .unwrap();
            let closed = tokio::time::timeout(Duration::from_secs(2), evil_lwt.read(&mut eof))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(forwarded.lock().unwrap().is_empty());

            // 3b. RETAIN=1 on PUBLISH (even to own allowed topic) -> dropped, never forwarded.
            forwarded.lock().unwrap().clear();
            let mut retain_pub = TokioTcpStream::connect(guard_addr).await.unwrap();
            retain_pub
                .write_all(&encode(Packet::Connect(Connect::new("retain-pub"))))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), retain_pub.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            let mut retained = Publish::new(
                "/fttr/maindev/data/1A2B3C4DA111/fttr_data.tar.gz",
                QoS::AtMostOnce,
                b"POISON_RETAINED".to_vec(),
            );
            retained.retain = true;
            retain_pub
                .write_all(&encode(Packet::Publish(retained)))
                .await
                .unwrap();
            let closed = tokio::time::timeout(Duration::from_secs(2), retain_pub.read(&mut eof))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!forwarded
                .lock()
                .unwrap()
                .concat()
                .windows(15)
                .any(|w| w == b"POISON_RETAINED"));

            // 3c. Will Retain=1 on CONNECT (even to own allowed topic) -> dropped before upstream.
            forwarded.lock().unwrap().clear();
            let mut retain_will = TokioTcpStream::connect(guard_addr).await.unwrap();
            let mut conn = Connect::new("will-retain-attacker");
            conn.last_will = Some(LastWill::new(
                "/fttr/maindev/data/1A2B3C4DA111/fttr_data.tar.gz",
                "WILL_RETAINED",
                QoS::AtMostOnce,
                true,
            ));
            retain_will
                .write_all(&encode(Packet::Connect(conn)))
                .await
                .unwrap();
            let closed = tokio::time::timeout(Duration::from_secs(2), retain_will.read(&mut eof))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(forwarded.lock().unwrap().is_empty());

            // 4. Attacker attempts to subscribe to telemetry wildcard -> dropped.
            forwarded.lock().unwrap().clear();
            let mut evil_sub = TokioTcpStream::connect(guard_addr).await.unwrap();
            evil_sub
                .write_all(&encode(Packet::Connect(Connect::new("sub-attacker"))))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), evil_sub.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            evil_sub
                .write_all(&encode(Packet::Subscribe(Subscribe::new(
                    "/fttr/maindev/data/#",
                    QoS::AtMostOnce,
                ))))
                .await
                .unwrap();
            let closed = tokio::time::timeout(Duration::from_secs(2), evil_sub.read(&mut eof))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));
            tokio::time::sleep(Duration::from_millis(50)).await;
            let sub_bytes = forwarded.lock().unwrap().concat();
            assert!(!sub_bytes.windows(20).any(|w| w == b"/fttr/maindev/data/#"));

            // 5. Oversized frame on LAN guard is closed immediately after fixed header.
            let mut oversize = TokioTcpStream::connect(guard_addr).await.unwrap();
            oversize
                .write_all(&encode(Packet::Connect(Connect::new("oversize-lan"))))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), oversize.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            let mut big_hdr = bytes::BytesMut::new();
            Packet::Publish(Publish::new(
                "/fttr/maindev/data/1A2B3C4DA111/fttr_data.tar.gz",
                QoS::AtMostOnce,
                vec![0; MAX_REMAINING_BYTES],
            ))
            .write(&mut big_hdr, usize::MAX)
            .unwrap();
            for byte in &big_hdr[..5] {
                oversize.write_all(&[*byte]).await.unwrap();
            }
            let closed = tokio::time::timeout(Duration::from_secs(2), oversize.read(&mut eof))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));

            guard_task.abort();
            backend_task.abort();
        });
    }

    #[test]
    fn lan_peer_admission_blocks_bridged_clients_non_mqtt_onus_and_stale_topology() {
        let listen = Ipv4Addr::new(192, 168, 1, 1);
        let mut reg = crate::mqtt_identity::Registry::new("lan-guard-test".into());
        assert_eq!(
            admit_lan_peer_in_registry(listen, listen, 1000, |_| vec![], &reg),
            PeerAdmission::LocalProbe
        );
        assert_eq!(
            admit_lan_peer_in_registry(Ipv4Addr::LOCALHOST, listen, 1000, |_| vec![], &reg),
            PeerAdmission::LocalProbe
        );
        // Before FTTR topology becomes active, remote LAN peers MUST fail closed.
        assert!(matches!(
            admit_lan_peer_in_registry(
                Ipv4Addr::new(192, 168, 1, 52),
                listen,
                1000,
                |_| vec!["1A2B3C4DA111".into()],
                &reg
            ),
            PeerAdmission::Denied(_)
        ));

        // Topology with one HL202 (sub-ONU + bridged laptop behind it) and one Huawei ONU.
        reg.update_topology(
            std::collections::BTreeMap::from([
                (1, "H3CT12345678".into()),
                (2, "HWTC87654321".into()),
            ]),
            Ok(std::collections::BTreeMap::from([
                ("1A2B3C4DA111".into(), "H3CT12345678".into()),
                ("021122334455".into(), "H3CT12345678".into()), // bridged client behind HL202
                ("029988776655".into(), "HWTC87654321".into()), // client/ONU behind non-MQTT ONU
            ])),
            1000,
        );

        // Non-MQTT ONU (HWTC) is ALWAYS rejected.
        assert!(matches!(
            admit_lan_peer_in_registry(
                Ipv4Addr::new(192, 168, 1, 60),
                listen,
                1000,
                |_| vec!["029988776655".into()],
                &reg
            ),
            PeerAdmission::Denied(_)
        ));

        // Cold-start HL202 before verification is admitted ONLY as OnboardingCandidate (never SubOnu).
        #[cfg(feature = "device-hl202")]
        assert_eq!(
            admit_lan_peer_in_registry(
                Ipv4Addr::new(192, 168, 1, 52),
                listen,
                1000,
                |_| vec!["1A2B3C4DA111".into()],
                &reg
            ),
            PeerAdmission::OnboardingCandidate {
                bound_mac: "1A2B3C4DA111".into(),
                serial: "H3CT12345678".into(),
            }
        );

        // Once the real HL202 management MAC is verified, ONLY that MAC gets SubOnu;
        // every bridged downstream client behind the same ONU is unconditionally denied!
        assert!(reg.promote_onboarding_verified("H3CT12345678", "1A2B3C4DA111", 1000));
        assert_eq!(
            admit_lan_peer_in_registry(
                Ipv4Addr::new(192, 168, 1, 52),
                listen,
                1000,
                |_| vec!["1A2B3C4DA111".into()],
                &reg
            ),
            PeerAdmission::SubOnu {
                bound_mac: "1A2B3C4DA111".into(),
                serial: "H3CT12345678".into(),
            }
        );
        assert!(matches!(
            admit_lan_peer_in_registry(
                Ipv4Addr::new(192, 168, 1, 55),
                listen,
                1000,
                |_| vec!["021122334455".into()],
                &reg
            ),
            PeerAdmission::Denied(_)
        ));

        // Ambiguous ARP (multiple MACs for one IP) fails closed even if one is verified.
        assert!(matches!(
            admit_lan_peer_in_registry(
                Ipv4Addr::new(192, 168, 1, 52),
                listen,
                1000,
                |_| vec!["1A2B3C4DA111".into(), "021122334455".into()],
                &reg
            ),
            PeerAdmission::Denied(_)
        ));

        // Stale topology (> FRESHNESS = 60s) fails closed.
        assert_eq!(
            admit_lan_peer_in_registry(
                Ipv4Addr::new(192, 168, 1, 52),
                listen,
                1060,
                |_| vec!["1A2B3C4DA111".into()],
                &reg
            ),
            PeerAdmission::SubOnu {
                bound_mac: "1A2B3C4DA111".into(),
                serial: "H3CT12345678".into(),
            }
        );
        assert!(matches!(
            admit_lan_peer_in_registry(
                Ipv4Addr::new(192, 168, 1, 52),
                listen,
                1061,
                |_| vec!["1A2B3C4DA111".into()],
                &reg
            ),
            PeerAdmission::Denied(_)
        ));
    }

    #[cfg(feature = "device-hl202")]
    #[test]
    fn lan_guard_onboarding_blocks_fake_telemetry_and_promotes_verified_hl202() {
        use rumqttc::{Connect, Publish, Subscribe};

        let encode = |packet: Packet| -> Vec<u8> {
            let mut buf = bytes::BytesMut::new();
            packet.write(&mut buf, usize::MAX).unwrap();
            buf.to_vec()
        };

        crate::runtime::block_on(async {
            let backend = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend_addr = backend.local_addr().unwrap();
            let forwarded = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let forwarded_bg = Arc::clone(&forwarded);
            let backend_task = tokio::spawn(async move {
                while let Ok((mut sock, _)) = backend.accept().await {
                    let forwarded = Arc::clone(&forwarded_bg);
                    tokio::spawn(async move {
                        let mut tmp = [0u8; 4096];
                        let mut sent_connack = false;
                        while let Ok(n) = sock.read(&mut tmp).await {
                            if n == 0 {
                                break;
                            }
                            forwarded.lock().unwrap().push(tmp[..n].to_vec());
                            if !sent_connack {
                                sent_connack = true;
                                let _ = sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                            }
                        }
                    });
                }
            });

            let promoted_pairs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
            let promoted_bg = Arc::clone(&promoted_pairs);
            let promote_fn: PromoteFn = Arc::new(move |serial: &str, mac: &str| {
                promoted_bg
                    .lock()
                    .unwrap()
                    .push((serial.to_owned(), mac.to_owned()));
                true
            });

            let guard_listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let guard_addr = guard_listener.local_addr().unwrap();
            let guard_task = tokio::spawn(async move {
                while let Ok((stream, peer)) = guard_listener.accept().await {
                    tokio::spawn(proxy_lan_connection(
                        stream,
                        backend_addr,
                        PeerAdmission::OnboardingCandidate {
                            bound_mac: "1A2B3C4DA111".into(),
                            serial: "H3CT12345678".into(),
                        },
                        peer,
                        "/fttr/health/999".into(),
                        test_proxy_config(
                            LAN_CONNECT_TIMEOUT,
                            LAN_FRAME_IO_TIMEOUT,
                            LAN_REVALIDATE_INTERVAL,
                            None,
                            Some(Arc::clone(&promote_fn)),
                        ),
                    ));
                }
            });

            let mut ack = [0u8; 4];
            let mut eof = [0u8; 1];

            // 1. Bridged client pretending to onboard cannot SUBSCRIBE /fttr/subdev/cmd/all.
            let mut sub_all = TokioTcpStream::connect(guard_addr).await.unwrap();
            sub_all
                .write_all(&encode(Packet::Connect(Connect::new("bridged-spy"))))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), sub_all.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            sub_all
                .write_all(&encode(Packet::Subscribe(Subscribe::new(
                    "/fttr/subdev/cmd/all",
                    QoS::AtMostOnce,
                ))))
                .await
                .unwrap();
            let closed = tokio::time::timeout(Duration::from_secs(2), sub_all.read(&mut eof))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));

            // 2. Fake/garbage telemetry PUBLISH is blocked BEFORE reaching rumqttd.
            forwarded.lock().unwrap().clear();
            let mut fake_pub = TokioTcpStream::connect(guard_addr).await.unwrap();
            fake_pub
                .write_all(&encode(Packet::Connect(Connect::new("bridged-poison"))))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), fake_pub.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            fake_pub
                .write_all(&encode(Packet::Publish(Publish::new(
                    "/fttr/maindev/data/1A2B3C4DA111/fttr_data.tar.gz",
                    QoS::AtMostOnce,
                    b"FAKE_POISON_DATA".to_vec(),
                ))))
                .await
                .unwrap();
            let closed = tokio::time::timeout(Duration::from_secs(2), fake_pub.read(&mut eof))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!forwarded
                .lock()
                .unwrap()
                .concat()
                .windows(16)
                .any(|w| w == b"FAKE_POISON_DATA"));
            assert!(promoted_pairs.lock().unwrap().is_empty());

            // 3. Valid HL202 telemetry archive with matching SN + sn promotes session to SubOnu.
            forwarded.lock().unwrap().clear();
            let valid_archive = hl202_telemetry_archive(&[
                ("SN", b"H3CT12345678\n"),
                ("sn", b"1a:2b:3c:4d:a1:11\n"),
            ]);
            let mut real_onu = TokioTcpStream::connect(guard_addr).await.unwrap();
            real_onu
                .write_all(&encode(Packet::Connect(Connect::new("real-hl202"))))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), real_onu.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            // Empty QoS 0 telemetry PUBLISH should be dropped without disconnecting or promoting.
            real_onu
                .write_all(&encode(Packet::Publish(Publish::new(
                    "/fttr/maindev/data/1A2B3C4DA111/fttr_data.tar.gz",
                    QoS::AtMostOnce,
                    Vec::new(),
                ))))
                .await
                .unwrap();
            real_onu
                .write_all(&encode(Packet::Publish(Publish::new(
                    "/fttr/maindev/data/1A2B3C4DA111/fttr_data.tar.gz",
                    QoS::AtMostOnce,
                    valid_archive,
                ))))
                .await
                .unwrap();
            // After promotion, /fttr/subdev/exec/<mac>/resp and /fttr/subdev/cmd/all work!
            real_onu
                .write_all(&encode(Packet::Subscribe(Subscribe::new(
                    "/fttr/subdev/cmd/all",
                    QoS::AtMostOnce,
                ))))
                .await
                .unwrap();
            real_onu
                .write_all(&encode(Packet::Publish(Publish::new(
                    "/fttr/subdev/exec/1A2B3C4DA111/resp",
                    QoS::AtMostOnce,
                    b"PROMOTED_RESP".to_vec(),
                ))))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(real_onu);
            assert_eq!(
                *promoted_pairs.lock().unwrap(),
                vec![("H3CT12345678".to_string(), "1A2B3C4DA111".to_string())]
            );
            assert!(forwarded
                .lock()
                .unwrap()
                .concat()
                .windows(13)
                .any(|w| w == b"PROMOTED_RESP"));

            guard_task.abort();
            backend_task.abort();
        });
    }

    #[test]
    fn lan_guard_closes_stalled_half_frame_and_trickle_slowloris_publish() {
        use rumqttc::Connect;

        let mut conn_bytes = bytes::BytesMut::new();
        Packet::Connect(Connect::new("slowloris-client"))
            .write(&mut conn_bytes, usize::MAX)
            .unwrap();

        assert_eq!(lan_idle_timeout_for_keep_alive(0), LAN_DEFAULT_IDLE_TIMEOUT);
        assert_eq!(lan_idle_timeout_for_keep_alive(10), LAN_MIN_IDLE_TIMEOUT);
        assert_eq!(lan_idle_timeout_for_keep_alive(60), Duration::from_secs(90));
        assert_eq!(lan_idle_timeout_for_keep_alive(65535), LAN_MAX_IDLE_TIMEOUT);

        crate::runtime::block_on(async {
            let backend = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend_addr = backend.local_addr().unwrap();
            let backend_task = tokio::spawn(async move {
                while let Ok((mut sock, _)) = backend.accept().await {
                    tokio::spawn(async move {
                        let mut tmp = [0u8; 256];
                        if sock.read(&mut tmp).await.unwrap_or(0) > 0 {
                            let _ = sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    });
                }
            });

            let guard_listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let guard_addr = guard_listener.local_addr().unwrap();
            let guard_task = tokio::spawn(async move {
                while let Ok((stream, peer)) = guard_listener.accept().await {
                    tokio::spawn(proxy_lan_connection(
                        stream,
                        backend_addr,
                        PeerAdmission::SubOnu {
                            bound_mac: "1A2B3C4DA111".into(),
                            serial: "H3CT12345678".into(),
                        },
                        peer,
                        "/fttr/health/999".into(),
                        test_proxy_config(
                            Duration::from_secs(2),
                            Duration::from_millis(180),
                            LAN_REVALIDATE_INTERVAL,
                            None,
                            None,
                        ),
                    ));
                }
            });

            // 1. Stalled half-frame header.
            let mut cli = TokioTcpStream::connect(guard_addr).await.unwrap();
            cli.write_all(&conn_bytes).await.unwrap();
            let mut ack = [0u8; 4];
            tokio::time::timeout(Duration::from_secs(2), cli.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ack, [0x20, 0x02, 0x00, 0x00]);
            cli.write_all(&[0x30, 20]).await.unwrap();
            let mut eof = [0u8; 1];
            let closed = tokio::time::timeout(Duration::from_secs(2), cli.read(&mut eof))
                .await
                .expect("stalled half-frame was not closed before timeout");
            assert!(matches!(closed, Ok(0) | Err(_)));

            // 2. Trickle Slowloris PUBLISH: valid topic sent, then 1 byte every 60ms (< 180ms
            //    frame_timeout). Whole-frame deadline MUST close connection around ~180ms.
            let mut trickle = TokioTcpStream::connect(guard_addr).await.unwrap();
            trickle.write_all(&conn_bytes).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), trickle.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            let topic = b"/fttr/maindev/data/1A2B3C4DA111";
            let payload_len = 80usize;
            let remaining_len = 2 + topic.len() + payload_len;
            let mut hdr = vec![0x30u8, remaining_len as u8];
            hdr.extend_from_slice(&(topic.len() as u16).to_be_bytes());
            hdr.extend_from_slice(topic);
            let started = StdInstant::now();
            trickle.write_all(&hdr).await.unwrap();
            let mut closed_early = false;
            for _ in 0..payload_len {
                tokio::time::sleep(Duration::from_millis(60)).await;
                if trickle.write_all(&[b'x']).await.is_err() {
                    closed_early = true;
                    break;
                }
                // Check if peer sent FIN while we are still trickling.
                if let Ok(Ok(0) | Err(_)) =
                    tokio::time::timeout(Duration::from_millis(5), trickle.read(&mut eof)).await
                {
                    closed_early = true;
                    break;
                }
            }
            assert!(
                closed_early,
                "trickle PUBLISH bypassed whole-frame deadline"
            );
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "trickle PUBLISH took too long to close: {:?}",
                started.elapsed()
            );

            guard_task.abort();
            backend_task.abort();
        });
    }

    #[test]
    fn lan_guard_revokes_active_session_on_periodic_revalidation_failure() {
        use rumqttc::Connect;

        let mut conn_bytes = bytes::BytesMut::new();
        Packet::Connect(Connect::new("reval-client"))
            .write(&mut conn_bytes, usize::MAX)
            .unwrap();

        crate::runtime::block_on(async {
            let backend = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend_addr = backend.local_addr().unwrap();
            let backend_task = tokio::spawn(async move {
                while let Ok((mut sock, _)) = backend.accept().await {
                    tokio::spawn(async move {
                        let mut tmp = [0u8; 256];
                        if sock.read(&mut tmp).await.unwrap_or(0) > 0 {
                            let _ = sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    });
                }
            });

            let admitted = Arc::new(AtomicBool::new(true));
            let admitted_bg = Arc::clone(&admitted);
            let reval: RevalidateFn = Arc::new(move || {
                let ok = admitted_bg.load(Ordering::Acquire);
                Box::pin(async move {
                    if ok {
                        PeerAdmission::SubOnu {
                            bound_mac: "1A2B3C4DA111".into(),
                            serial: "H3CT12345678".into(),
                        }
                    } else {
                        PeerAdmission::Denied("peer ARP/FDB revoked")
                    }
                })
            });

            let guard_listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let guard_addr = guard_listener.local_addr().unwrap();
            let guard_task = tokio::spawn(async move {
                if let Ok((stream, peer)) = guard_listener.accept().await {
                    proxy_lan_connection(
                        stream,
                        backend_addr,
                        PeerAdmission::SubOnu {
                            bound_mac: "1A2B3C4DA111".into(),
                            serial: "H3CT12345678".into(),
                        },
                        peer,
                        "/fttr/health/999".into(),
                        test_proxy_config(
                            Duration::from_secs(2),
                            Duration::from_secs(2),
                            Duration::from_millis(50),
                            Some(reval),
                            None,
                        ),
                    )
                    .await;
                }
            });

            let mut cli = TokioTcpStream::connect(guard_addr).await.unwrap();
            cli.write_all(&conn_bytes).await.unwrap();
            let mut ack = [0u8; 4];
            tokio::time::timeout(Duration::from_secs(2), cli.read_exact(&mut ack))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ack, [0x20, 0x02, 0x00, 0x00]);

            // Session remains open across a healthy revalidation tick.
            tokio::time::sleep(Duration::from_millis(80)).await;
            cli.write_all(&[0xC0, 0x00]).await.unwrap(); // PINGREQ

            // Revoke peer admission -> idle session MUST be forcibly closed promptly.
            admitted.store(false, Ordering::Release);
            let mut eof = [0u8; 1];
            let closed = tokio::time::timeout(Duration::from_secs(2), cli.read(&mut eof))
                .await
                .expect("revoked session was not closed by revalidator");
            assert!(matches!(closed, Ok(0) | Err(_)));

            guard_task.abort();
            backend_task.abort();
        });
    }

    #[test]
    fn peer_connection_tracker_pool_headroom_and_log_limiter() {
        // Reserve ample rumqttd headroom above LAN + LocalProbe caps for loopback clients.
        assert!(
            RUMQTTD_MAX_CONNECTIONS >= MAX_LAN_CONNECTIONS + MAX_LOCAL_PROBE_CONNECTIONS + 32,
            "rumqttd pool must reserve slots for LocalProbe and loopback clients"
        );

        let tracker = Arc::new(PeerConnectionTracker::default_tracker());
        let ip = Ipv4Addr::new(192, 168, 1, 52);
        let sub = PeerAdmission::SubOnu {
            bound_mac: "1A2B3C4DA111".into(),
            serial: "H3CT12345678".into(),
        };
        let mut guards = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_PEER_MAC {
            guards.push(tracker.try_acquire(ip, &sub).unwrap());
        }
        assert!(!tracker.has_ip_capacity(ip));
        assert!(tracker.try_acquire(ip, &sub).is_err());
        // Even from a different IP, the same MAC is capped.
        assert!(tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 53), &sub)
            .is_err());
        guards.pop();
        assert!(tracker.has_ip_capacity(ip));
        guards.clear();

        // Onboarding cap per ONU serial.
        let onboard_a = PeerAdmission::OnboardingCandidate {
            bound_mac: "020000000001".into(),
            serial: "H3CT12345678".into(),
        };
        let onboard_b = PeerAdmission::OnboardingCandidate {
            bound_mac: "020000000002".into(),
            serial: "H3CT12345678".into(),
        };
        let onboard_c = PeerAdmission::OnboardingCandidate {
            bound_mac: "020000000003".into(),
            serial: "H3CT12345678".into(),
        };
        let g1 = tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 61), &onboard_a)
            .unwrap();
        let g2 = tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 62), &onboard_b)
            .unwrap();
        assert!(tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 63), &onboard_c)
            .is_err());
        g1.release_onboarding();
        let g3 = tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 63), &onboard_c)
            .unwrap();
        drop((g1, g2, g3));

        // Rate-limited guard logger allows burst, suppresses flood, reports suppressed on next window.
        let limiter = GuardLogLimiter::new(Duration::from_secs(10), 3);
        let t0 = StdInstant::now();
        assert_eq!(limiter.allow_at(t0), (true, 0));
        assert_eq!(limiter.allow_at(t0), (true, 0));
        assert_eq!(limiter.allow_at(t0), (true, 0));
        assert_eq!(limiter.allow_at(t0), (false, 0));
        assert_eq!(limiter.allow_at(t0), (false, 0));
        assert_eq!(limiter.allow_at(t0 + Duration::from_secs(10)), (true, 2));

        // Per-IP pending ARP cap prevents a single LAN host from exhausting global arp_permits.
        let p1 = tracker.try_acquire_pending_arp(ip).unwrap();
        let p2 = tracker.try_acquire_pending_arp(ip).unwrap();
        assert!(tracker.try_acquire_pending_arp(ip).is_err());
        let p_other = tracker
            .try_acquire_pending_arp(Ipv4Addr::new(192, 168, 1, 99))
            .unwrap();
        drop(p1);
        let p3 = tracker.try_acquire_pending_arp(ip).unwrap();
        drop((p2, p3, p_other));

        // Transient accept errors (EMFILE/ECONNABORTED) are non-fatal; EBADF is fatal.
        assert!(!is_fatal_accept_error(&std::io::Error::from_raw_os_error(
            libc::EMFILE
        )));
        assert!(!is_fatal_accept_error(&std::io::Error::from_raw_os_error(
            libc::ECONNABORTED
        )));
        assert!(is_fatal_accept_error(&std::io::Error::from_raw_os_error(
            libc::EBADF
        )));
    }

    #[test]
    fn lan_guard_connect_blocks_persistent_sessions_reserved_ids_and_cross_onu_takeover() {
        use rumqttc::Connect;

        let connect_body = |client_id: &str, clean_session: bool| -> Vec<u8> {
            let mut conn = Connect::new(client_id);
            conn.clean_session = clean_session;
            let mut buf = bytes::BytesMut::new();
            Packet::Connect(conn).write(&mut buf, usize::MAX).unwrap();
            // Skip fixed header (byte1 + remaining_len varint).
            let mut idx = 1usize;
            while (buf[idx] & 0x80) != 0 {
                idx += 1;
            }
            buf[idx + 1..].to_vec()
        };

        let sub_a = PeerAdmission::SubOnu {
            bound_mac: "1A2B3C4DA111".into(),
            serial: "H3CT12345678".into(),
        };
        let sub_b = PeerAdmission::SubOnu {
            bound_mac: "1A2B3C4DA222".into(),
            serial: "H3CT87654321".into(),
        };
        let health = "/fttr/health/999";

        // clean_session=0 is accepted at the proxy boundary for stock HL202 compatibility,
        // and normalized to clean_session=1 before forwarding to rumqttd.
        assert!(validate_connect_packet(&connect_body("hl202-1", false), &sub_a, health).is_ok());
        let mut persistent_frame = vec![
            0x10, 0x13, 0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0x00, 0x0e, 0x10, 0x00, 0x07,
            b'h', b'l', b'2', b'0', b'2', b'-', b'1',
        ];
        let sanitized = rewrite_connect_frame(&persistent_frame, 2, None, true)
            .unwrap()
            .expect("clean_session=0 should be rewritten");
        assert_eq!(sanitized[9], 0x02);
        persistent_frame[9] = 0x02;
        assert_eq!(sanitized, persistent_frame);
        // Reserved "fttr-" prefix (case-insensitive) is rejected on remote LAN peers,
        // protecting fttr-health-r / fttr-health-w-* from remote disconnect crashes.
        assert!(
            validate_connect_packet(&connect_body("fttr-health-r", true), &sub_a, health).is_err()
        );
        assert!(
            validate_connect_packet(&connect_body("FTTR-health-w-0", true), &sub_a, health)
                .is_err()
        );
        // Oversized client_id (> 64 bytes) is rejected on remote LAN peers.
        let long_id = "a".repeat(MAX_LAN_CLIENT_ID_BYTES + 1);
        assert!(validate_connect_packet(&connect_body(&long_id, true), &sub_a, health).is_err());
        // Control characters in client_id are rejected.
        assert!(validate_connect_packet(&connect_body("bad\nid", true), &sub_a, health).is_err());
        // Normal clean_session=1 LAN client succeeds.
        assert!(validate_connect_packet(&connect_body("hl202-ok", true), &sub_a, health).is_ok());
        // LocalProbe is still permitted to use "fttr-health-r".
        assert!(validate_connect_packet(
            &connect_body("fttr-health-r", true),
            &PeerAdmission::LocalProbe,
            health
        )
        .is_ok());

        // Cross-sub-ONU client_id isolation: sub_b cannot hijack sub_a's active client_id,
        // while sub_a can reconnect with its own client_id and sub_b can use a distinct ID.
        let tracker = Arc::new(PeerConnectionTracker::default_tracker());
        let ga1 = tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 51), &sub_a)
            .unwrap();
        let ga2 = tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 51), &sub_a)
            .unwrap();
        let gb1 = tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 52), &sub_b)
            .unwrap();
        assert!(ga1.claim_client_id("shared-client").is_ok());
        assert!(ga2.claim_client_id("shared-client").is_ok());
        assert!(gb1.claim_client_id("shared-client").is_err());
        assert!(gb1.claim_client_id("sub-b-client").is_ok());
        drop((ga1, ga2));
        let gb2 = tracker
            .try_acquire(Ipv4Addr::new(192, 168, 1, 52), &sub_b)
            .unwrap();
        assert!(gb2.claim_client_id("shared-client").is_ok());
        drop((gb1, gb2));
    }

    #[test]
    fn onboarding_candidate_times_out_despite_pingreq_and_cannot_squat_client_id() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let backend_listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend_addr = backend_listener.local_addr().unwrap();
            let backend_task = tokio::spawn(async move {
                if let Ok((mut s, _)) = backend_listener.accept().await {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        // Reply CONNACK on CONNECT, PINGRESP on PINGREQ
                        if buf[0] == 0x10 {
                            let _ = s.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                        } else if buf[0] == 0xc0 {
                            let _ = s.write_all(&[0xd0, 0x00]).await;
                        }
                    }
                }
            });

            let proxy_listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = proxy_listener.local_addr().unwrap();
            let tracker = Arc::new(PeerConnectionTracker::default_tracker());
            let candidate = PeerAdmission::OnboardingCandidate {
                bound_mac: "AABBCCDDEEFF".into(),
                serial: "H3CT11112222".into(),
            };
            let candidate_guard = Arc::new(
                tracker
                    .try_acquire(Ipv4Addr::new(192, 168, 1, 90), &candidate)
                    .unwrap(),
            );
            let proxy_guard = Arc::clone(&candidate_guard);
            let proxy_task = tokio::spawn(async move {
                let (client, peer_addr) = proxy_listener.accept().await.unwrap();
                proxy_lan_connection(
                    client,
                    backend_addr,
                    candidate,
                    peer_addr,
                    "/fttr/health/1".into(),
                    ProxyConfig {
                        connect_timeout: Duration::from_secs(2),
                        onboarding_verify_timeout: Duration::from_millis(250),
                        frame_timeout: Duration::from_secs(2),
                        revalidate_interval: Duration::from_secs(10),
                        log_limiter: Arc::new(GuardLogLimiter::default_limiter()),
                        revalidate: None,
                        promote_verified: None,
                        peer_guard: Some(proxy_guard),
                    },
                )
                .await;
            });

            let mut client = TokioTcpStream::connect(proxy_addr).await.unwrap();
            let mut connect_pkt = vec![
                0x10, 0x18, 0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0x02, 0x00, 0x3c, 0x00, 0x0c,
            ];
            connect_pkt.extend_from_slice(b"hl202-target");
            client.write_all(&connect_pkt).await.unwrap();
            let mut connack = [0u8; 4];
            client.read_exact(&mut connack).await.unwrap();
            assert_eq!(connack, [0x20, 0x02, 0x00, 0x00]);

            // While unverified candidate is connected, a verified SubOnu MUST still be
            // able to claim the same client_id (candidate did not squat it).
            let real_sub = PeerAdmission::SubOnu {
                bound_mac: "112233445566".into(),
                serial: "H3CT11112222".into(),
            };
            let real_guard = tracker
                .try_acquire(Ipv4Addr::new(192, 168, 1, 91), &real_sub)
                .unwrap();
            assert!(real_guard.claim_client_id("hl202-target").is_ok());

            // Sending PINGREQ repeatedly must NOT keep the unverified candidate alive past
            // onboarding_verify_timeout.
            let mut closed = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < deadline {
                if client.write_all(&[0xc0, 0x00]).await.is_err() {
                    closed = true;
                    break;
                }
                let mut resp = [0u8; 2];
                match tokio::time::timeout(Duration::from_millis(80), client.read(&mut resp)).await
                {
                    Ok(Ok(0)) | Ok(Err(_)) => {
                        closed = true;
                        break;
                    }
                    _ => {}
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            assert!(
                closed,
                "unverified onboarding candidate stayed open past deadline"
            );
            let _ = tokio::time::timeout(Duration::from_secs(1), proxy_task).await;
            drop(real_guard);
            drop(candidate_guard);
            backend_task.abort();
        });
    }

    #[test]
    fn rewrite_connect_client_id_updates_varint_and_preserves_trailing_fields() {
        // Construct a CONNECT frame whose body crosses the 127 -> 128 byte varint boundary
        // when the client_id is replaced with a longer isolated identifier.
        let mut body = Vec::new();
        body.extend_from_slice(&[0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0x82, 0x00, 0x3c]);
        body.extend_from_slice(&[0x00, 0x02, b'i', b'd']); // client_id = "id"
        let username = "u".repeat(106);
        body.extend_from_slice(&(username.len() as u16).to_be_bytes());
        body.extend_from_slice(username.as_bytes());
        assert_eq!(body.len(), 122); // fits in 1-byte Remaining Length

        let mut frame = vec![0x10, body.len() as u8];
        frame.extend_from_slice(&body);

        let isolated = "fttr-ob-AABBCCDDEEFF-42";
        let rewritten = rewrite_connect_client_id(&frame, 2, isolated).unwrap();
        assert_eq!(rewritten[0], 0x10);
        // New body length is 122 - 2 + 23 = 143 -> 2-byte varint [0x8f, 0x01].
        assert_eq!(&rewritten[1..3], &[0x8f, 0x01]);
        let new_body = &rewritten[3..];
        assert_eq!(new_body.len(), 143);
        let mut pos = 0;
        assert_eq!(read_mqtt_str(new_body, &mut pos).unwrap(), "MQTT");
        pos += 4;
        assert_eq!(read_mqtt_str(new_body, &mut pos).unwrap(), isolated);
        assert_eq!(read_mqtt_str(new_body, &mut pos).unwrap(), username);
        assert_eq!(pos, new_body.len());
    }

    #[test]
    fn onboarding_candidates_get_distinct_isolated_upstream_client_ids() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let backend_listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend_addr = backend_listener.local_addr().unwrap();
            let seen_ids = Arc::new(Mutex::new(Vec::<String>::new()));
            let seen_for_backend = Arc::clone(&seen_ids);
            let backend_task = tokio::spawn(async move {
                for _ in 0..2 {
                    if let Ok((mut s, _)) = backend_listener.accept().await {
                        let mut buf = [0u8; 512];
                        if let Ok(n) = s.read(&mut buf).await {
                            if n > 2 && buf[0] == 0x10 {
                                let mut rem_len_bytes = 1usize;
                                while (buf[rem_len_bytes] & 0x80) != 0 {
                                    rem_len_bytes += 1;
                                }
                                let body = &buf[1 + rem_len_bytes..n];
                                let mut pos = 0;
                                let _ = read_mqtt_str(body, &mut pos).unwrap();
                                pos += 4;
                                let cid = read_mqtt_str(body, &mut pos).unwrap().to_owned();
                                seen_for_backend.lock().unwrap().push(cid);
                                let _ = s.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                            }
                        }
                    }
                }
            });

            let proxy_listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = proxy_listener.local_addr().unwrap();
            let proxy_task = tokio::spawn(async move {
                for _ in 0..2 {
                    let (client, peer_addr) = proxy_listener.accept().await.unwrap();
                    let candidate = PeerAdmission::OnboardingCandidate {
                        bound_mac: "AABBCCDDEEFF".into(),
                        serial: "H3CT11112222".into(),
                    };
                    tokio::spawn(async move {
                        proxy_lan_connection(
                            client,
                            backend_addr,
                            candidate,
                            peer_addr,
                            "/fttr/health/1".into(),
                            ProxyConfig {
                                connect_timeout: Duration::from_secs(2),
                                onboarding_verify_timeout: Duration::from_secs(2),
                                frame_timeout: Duration::from_secs(2),
                                revalidate_interval: Duration::from_secs(10),
                                log_limiter: Arc::new(GuardLogLimiter::default_limiter()),
                                revalidate: None,
                                promote_verified: None,
                                peer_guard: None,
                            },
                        )
                        .await;
                    });
                }
            });

            let mut connect_pkt = vec![
                0x10, 0x18, 0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0x02, 0x00, 0x3c, 0x00, 0x0c,
            ];
            connect_pkt.extend_from_slice(b"hl202-target");

            for _ in 0..2 {
                let mut client = TokioTcpStream::connect(proxy_addr).await.unwrap();
                client.write_all(&connect_pkt).await.unwrap();
                let mut connack = [0u8; 4];
                client.read_exact(&mut connack).await.unwrap();
                assert_eq!(connack, [0x20, 0x02, 0x00, 0x00]);
            }

            let _ = tokio::time::timeout(Duration::from_secs(2), backend_task).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), proxy_task).await;

            let ids = seen_ids.lock().unwrap().clone();
            assert_eq!(ids.len(), 2);
            assert!(ids[0].starts_with("fttr-ob-AABBCCDDEEFF-"));
            assert!(ids[1].starts_with("fttr-ob-AABBCCDDEEFF-"));
            assert_ne!(ids[0], ids[1]);
            assert_ne!(ids[0], "hl202-target");
            assert_ne!(ids[1], "hl202-target");
        });
    }

    #[test]
    fn onboarding_candidate_batch_subscribe_isolates_cmd_all_and_blocks_foreign_mac() {
        let candidate = PeerAdmission::OnboardingCandidate {
            bound_mac: "1A2B3C4DA111".into(),
            serial: "H3CT12345678".into(),
        };
        let encode_sub_body = |topics: &[(&str, u8)]| {
            let mut body = vec![0x02, 0x1b];
            for (topic, qos) in topics {
                body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
                body.extend_from_slice(topic.as_bytes());
                body.push(*qos);
            }
            body
        };

        // Standalone /fttr/subdev/cmd/all remains blocked.
        let only_all = encode_sub_body(&[("/fttr/subdev/cmd/all", 0)]);
        assert!(sanitize_subscribe_packet(&only_all, &candidate).is_err());

        // Batch subscribe with own MAC topics rewrites cmd/all to isolated noop.
        let batch = encode_sub_body(&[
            ("/fttr/subdev/cmd/all", 0),
            ("/fttr/subdev/cmd/1A2B3C4DA111", 0),
            ("/fttr/subdev/exec/1A2B3C4DA111", 1),
        ]);
        let rewritten = sanitize_subscribe_packet(&batch, &candidate)
            .unwrap()
            .expect("batch subscribe should rewrite cmd/all");
        assert_eq!(rewritten[0], 0x82);
        let mut idx = 1usize;
        while (rewritten[idx] & 0x80) != 0 {
            idx += 1;
        }
        let body = &rewritten[idx + 1..];
        assert_eq!(&body[..2], &[0x02, 0x1b]);
        let mut pos = 2usize;
        let t1 = read_mqtt_str(body, &mut pos).unwrap();
        let q1 = body[pos];
        pos += 1;
        let t2 = read_mqtt_str(body, &mut pos).unwrap();
        let q2 = body[pos];
        pos += 1;
        let t3 = read_mqtt_str(body, &mut pos).unwrap();
        let q3 = body[pos];
        pos += 1;
        assert_eq!(pos, body.len());
        assert_eq!(t1, "/fttr/subdev/unverified/1A2B3C4DA111/noop");
        assert_eq!(q1, 0);
        assert_eq!(t2, "/fttr/subdev/cmd/1A2B3C4DA111");
        assert_eq!(q2, 0);
        assert_eq!(t3, "/fttr/subdev/exec/1A2B3C4DA111");
        assert_eq!(q3, 1);

        // Batch subscribe containing another ONU's MAC remains blocked.
        let foreign = encode_sub_body(&[
            ("/fttr/subdev/cmd/all", 0),
            ("/fttr/subdev/cmd/1A2B3C4DA222", 0),
        ]);
        assert!(sanitize_subscribe_packet(&foreign, &candidate).is_err());
    }
}
