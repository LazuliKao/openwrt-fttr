use super::{
    connection_request_http::{Outcome, Target},
    Device, State, TaskState,
};
use crate::provisioning::model::ConnectionRequest;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(super) struct Proof {
    pub(super) config: ConnectionRequest,
    target: Target,
    endpoint: String,
    started: Instant,
    authenticated: bool,
    sent_credentials: bool,
    session: Option<String>,
    dispatched: Option<u64>,
    completed: bool,
}

pub(super) fn target(device: &Device, config: &ConnectionRequest) -> Result<Target, Outcome> {
    let mut urls = device.inform["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| {
            matches!(
                p["name"].as_str(),
                Some(
                    "InternetGatewayDevice.ManagementServer.ConnectionRequestURL"
                        | "Device.ManagementServer.ConnectionRequestURL"
                )
            )
        });
    let url = urls
        .next()
        .and_then(|p| p["value"].as_str())
        .ok_or(Outcome::InvalidUrl)?;
    if urls.next().is_some() {
        return Err(Outcome::InvalidUrl);
    }
    if !config.path.is_empty() {
        let (scheme, rest) = url.split_once("://").ok_or(Outcome::InvalidUrl)?;
        let boundary = rest.find(['/', '?']).unwrap_or(rest.len());
        let authority = &rest[..boundary];
        let rewritten = format!("{scheme}://{authority}{}", config.path);
        return Target::parse(&rewritten, &device.peer).map(|t| t.effective(config));
    }
    Target::parse(url, &device.peer).map(|t| t.effective(config))
}

/// Resolve a pre-Inform static Connection Request target from `config.mac`
/// using local DHCP leases first, then the kernel ARP table.
pub(super) fn static_target(config: &ConnectionRequest) -> Result<Target, Outcome> {
    let mac = config.mac.as_deref().ok_or(Outcome::InvalidUrl)?;
    let ip = resolve_mac_ip(mac).ok_or(Outcome::AddressUnresolved)?;
    Ok(Target::from_static(ip, config))
}

fn resolve_mac_ip(mac: &str) -> Option<std::net::IpAddr> {
    let leases = std::fs::read_to_string("/tmp/dhcp.leases").unwrap_or_default();
    let arp = std::fs::read_to_string("/proc/net/arp").unwrap_or_default();
    resolve_ip_from_sources(mac, &leases, &arp)
}

pub(super) fn resolve_ip_from_sources(
    mac: &str,
    leases_content: &str,
    arp_content: &str,
) -> Option<std::net::IpAddr> {
    for line in leases_content.lines() {
        let mut fields = line.split_whitespace();
        let (_expiry, lease_mac, ip) = match (fields.next(), fields.next(), fields.next()) {
            (Some(e), Some(m), Some(ip)) => (e, m, ip),
            _ => continue,
        };
        if lease_mac.eq_ignore_ascii_case(mac) {
            if let Ok(addr) = ip.parse::<std::net::IpAddr>() {
                if !addr.is_unspecified() {
                    return Some(addr);
                }
            }
        }
    }
    for line in arp_content.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let (ip, _hw_type, flags, hw_addr) =
            match (fields.next(), fields.next(), fields.next(), fields.next()) {
                (Some(ip), Some(hw), Some(flags), Some(mac)) => (ip, hw, flags, mac),
                _ => continue,
            };
        if flags == "0x0" || !hw_addr.eq_ignore_ascii_case(mac) {
            continue;
        }
        if let Ok(addr) = ip.parse::<std::net::IpAddr>() {
            if !addr.is_unspecified() {
                return Some(addr);
            }
        }
    }
    None
}

impl Proof {
    pub(super) fn config(&self) -> ConnectionRequest {
        self.config.clone()
    }
    pub(super) fn new(
        device: &Device,
        config: &ConnectionRequest,
        target: Target,
        started: Instant,
    ) -> Self {
        Self {
            config: config.clone(),
            target,
            endpoint: device.endpoint_id.clone(),
            started,
            authenticated: false,
            sent_credentials: false,
            session: None,
            dispatched: None,
            completed: false,
        }
    }

    pub(super) fn current(&self, device: &Device, config: &ConnectionRequest) -> bool {
        self.config.same_policy(config)
            && config.enabled
            && config.credentials_available()
            && config
                .authorization
                .load(std::sync::atomic::Ordering::Acquire)
            && self.endpoint == device.endpoint_id
            && target(device, config).as_ref() == Ok(&self.target)
    }

    pub(super) fn ready(&self, device: &Device, config: &ConnectionRequest) -> bool {
        self.authenticated
            && self.completed
            && self.started.elapsed() <= Duration::from_secs(30)
            && self.current(device, config)
    }

    pub(super) fn same_attempt(&self, other: &Self) -> bool {
        self.started == other.started
    }

    pub(super) fn authenticated(&mut self, attempt: Instant, accepted: bool) {
        if self.started == attempt {
            self.authenticated = accepted;
        }
    }

    pub(super) fn sending_credentials(&mut self) {
        self.sent_credentials = true;
    }

    pub(super) fn inform(&mut self, device: &Device, session: &str) -> Option<Instant> {
        if self.sent_credentials
            && !self.completed
            && self.started.elapsed() <= Duration::from_secs(30)
            && self.current(device, &self.config)
            && device.inform["events"]
                .as_array()
                .is_some_and(|events| events.iter().any(|e| e == "6 CONNECTION REQUEST"))
        {
            self.session = Some(session.into());
            self.dispatched = None;
            Some(self.started)
        } else {
            None
        }
    }
}

pub(super) fn dispatched(state: &mut State, device: &str, session: &str, id: u64) {
    let Some(proof) = state.connection_request_proofs.get_mut(device) else {
        return;
    };
    if proof.session.as_deref() == Some(session)
        && proof.started.elapsed() <= Duration::from_secs(30)
        && state
            .tasks
            .get(&id)
            .is_some_and(|task| task.device == device && task.method == "GetParameterValues")
    {
        proof.dispatched = Some(id);
    }
}

pub(super) fn completed(state: &mut State, device: &str, session: &str) {
    let Some(proof) = state.connection_request_proofs.get_mut(device) else {
        return;
    };
    if proof.session.as_deref() == Some(session)
        && proof.started.elapsed() <= Duration::from_secs(30)
        && proof
            .dispatched
            .and_then(|id| state.tasks.get(&id))
            .is_some_and(|task| {
                task.device == device
                    && task.method == "GetParameterValues"
                    && task.state == TaskState::Completed
            })
    {
        proof.completed = true;
        super::connection_request::wake();
    }
}

pub(super) fn ready(state: &State, device: &str, config: &ConnectionRequest) -> bool {
    state
        .connection_request_proofs
        .get(device)
        .zip(state.devices.get(device))
        .is_some_and(|(proof, device)| proof.ready(device, config))
}
