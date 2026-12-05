//! Host-side downstream bridge policy, independent of the optical port gate.
use super::command::run_sync;
use crate::{config, platform::resources::Resources};
use fttr_api::{uci_defaults::downstream, DownstreamPort, DownstreamStatus};
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};

const NET: &str = "/sys/class/net";
const RECEIPTS: &str = "/var/run/fttr-downstream";

#[derive(Clone, Copy)]
pub(crate) enum PortActivation {
    OpticalGate,
    BridgeService,
}

#[derive(Debug, PartialEq, Eq)]
struct Intent {
    bridge: String,
    bridge_ports: Option<u8>,
}

fn valid_bridge(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value.len() <= 15
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub(crate) fn validate_config(view: &config::View) -> Result<(), String> {
    Intent::from_view(view).map(|_| ())
}

impl Intent {
    fn from_view(view: &config::View) -> Result<Self, String> {
        let mut sections = view
            .sections
            .iter()
            .filter(|s| s.kind == "downstream" || s.name.as_deref() == Some("downstream"));
        let mut bridge = None;
        let mut bridge_ports = None;
        if let Some(section) = sections.next() {
            if section.kind != "downstream"
                || section.name.as_deref() != Some("downstream")
                || sections.next().is_some()
            {
                return Err("downstream requires one named downstream section".into());
            }
            for option in &section.options {
                if option.is_list {
                    return Err("downstream requires scalar options".into());
                }
                match option.key.as_str() {
                    "bridge" if bridge.is_none() => {
                        if !valid_bridge(&option.value) {
                            return Err("downstream bridge must be a Linux interface name (1..15 characters)".into());
                        }
                        bridge = Some(option.value.as_str());
                    }
                    "bridge_ports" if bridge_ports.is_none() => {
                        bridge_ports = Some(
                            option
                                .value
                                .parse::<u8>()
                                .ok()
                                .filter(|n| {
                                    option.value.bytes().all(|b| b.is_ascii_digit())
                                        && (1..=128).contains(n)
                                })
                                .ok_or("downstream bridge_ports must be 1..128")?,
                        );
                    }
                    "bridge" | "bridge_ports" => {
                        return Err(format!("downstream: duplicate option {}", option.key))
                    }
                    key => return Err(format!("downstream: unsupported option {key}")),
                }
            }
        }
        Ok(Self {
            bridge: bridge.unwrap_or(downstream::BRIDGE).into(),
            bridge_ports: bridge_ports.or(downstream::BRIDGE_PORTS),
        })
    }

    fn selects(&self, number: u8) -> bool {
        self.bridge_ports.is_none_or(|limit| number <= limit)
    }
}

struct Downstream {
    activation: PortActivation,
    resources: &'static Resources,
    verify_port: fn(&str, u8) -> bool,
    ready: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    intent: Result<Intent, String>,
    reconcile_lock: Mutex<()>,
    errors: Mutex<(Option<String>, BTreeMap<&'static str, String>)>,
}

static SERVICE: OnceLock<Downstream> = OnceLock::new();

const RECONCILE_ACTIVE_INTERVAL: Duration = Duration::from_secs(3);
const RECONCILE_STEADY_INTERVAL: Duration = Duration::from_secs(15);

pub(crate) fn start(
    activation: PortActivation,
    resources: &'static Resources,
    verify_port: fn(&str, u8) -> bool,
    ready: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
) {
    let service = SERVICE.get_or_init(|| Downstream {
        activation,
        resources,
        verify_port,
        ready,
        stopping,
        intent: load_intent(),
        reconcile_lock: Mutex::new(()),
        errors: Mutex::default(),
    });
    if let Err(error) = thread::Builder::new()
        .name("fttr-downstream".into())
        .spawn(move || {
            while !service.stopping.load(Ordering::Acquire) {
                let steady = if service.ready.load(Ordering::Acquire) {
                    matches!(service.reconcile_inner(), Ok(false))
                } else {
                    false
                };
                let interval = if steady {
                    RECONCILE_STEADY_INTERVAL
                } else {
                    RECONCILE_ACTIVE_INTERVAL
                };
                thread::sleep(interval);
            }
        })
    {
        eprintln!("[-] Downstream bridge worker: {error}");
    }
}

fn load_intent() -> Result<Intent, String> {
    let view = config::committed(Path::new("/etc/config/fttr"))?;
    Intent::from_view(&view)
}

pub(crate) fn setup_bridge() -> io::Result<()> {
    SERVICE
        .get()
        .ok_or_else(|| io::Error::other("downstream service is unavailable"))?
        .reconcile()
}

pub(crate) fn status() -> Option<DownstreamStatus> {
    SERVICE.get().map(Downstream::status)
}

fn net(name: &str) -> PathBuf {
    Path::new(NET).join(name)
}

fn master(iface: &str) -> Option<String> {
    fs::read_link(net(iface).join("master"))
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_owned)
}

fn index(iface: &str) -> io::Result<u32> {
    fs::read_to_string(net(iface).join("ifindex"))?
        .trim()
        .parse()
        .map_err(io::Error::other)
}

fn membership(iface: &str, bridge: &str) -> io::Result<String> {
    if master(iface).as_deref() != Some(bridge) {
        return Err(io::Error::other("bridge membership changed"));
    }
    // brport is recreated when a port is detached and reattached, even to the same bridge.
    let attachment = fs::metadata(net(iface).join("brport"))?.ino();
    Ok(format!(
        "{} {} {attachment} {bridge}\n",
        index(iface)?,
        index(bridge)?
    ))
}

pub(crate) fn owns_membership(iface: &str, bridge: &str) -> bool {
    fs::read_to_string(Path::new(RECEIPTS).join(iface))
        .ok()
        .zip(membership(iface, bridge).ok())
        .is_some_and(|(receipt, live)| receipt == live)
}

pub(crate) fn network_references_interface(network: &str, iface: &str) -> bool {
    network
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
        .any(|word| {
            word == iface
                || word
                    .strip_prefix(iface)
                    .is_some_and(|suffix| suffix.starts_with('.'))
        })
}

fn link(args: &[&str]) -> io::Result<()> {
    let mut command = vec!["link", "set", "dev"];
    command.extend_from_slice(args);
    run_sync("ip", &command, Duration::from_secs(2)).map(|_| ())
}

fn bring_up(iface: &str) -> io::Result<bool> {
    let flags = fs::read_to_string(net(iface).join("flags"))?;
    let flags =
        u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).map_err(io::Error::other)?;
    if flags & 1 == 0 {
        link(&[iface, "up"])?;
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn prepare_management(resources: &Resources) -> io::Result<()> {
    let mut errors = Vec::new();
    for iface in resources.management_interfaces {
        if net(iface).exists() {
            if let Err(error) = bring_up(iface) {
                errors.push(format!("{iface}: {error}"));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(errors.join("; ")))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Change {
    Keep,
    Attach,
    Detach,
    Move,
    Conflict,
    Wait,
}

fn change(
    selected: bool,
    available: bool,
    current: Option<&str>,
    target: &str,
    owned: bool,
    external: bool,
) -> Change {
    match (selected, current, owned && !external) {
        (true, Some(name), _) if name == target => Change::Keep,
        (true, Some(_), false) => Change::Conflict,
        (true, None, _) if external => Change::Conflict,
        (true, _, _) if !available => Change::Wait,
        (true, None, _) => Change::Attach,
        (true, Some(_), true) => Change::Move,
        (false, Some(_), true) => Change::Detach,
        (false, Some(_), false) => Change::Conflict,
        _ => Change::Keep,
    }
}

fn apply_port(
    iface: &str,
    selected: bool,
    bridge: &str,
    network: &io::Result<String>,
    activate: bool,
) -> io::Result<bool> {
    let mut changed = false;
    let current = master(iface);
    let owned = current
        .as_deref()
        .is_some_and(|name| owns_membership(iface, name));
    // Failed reads cannot establish that netifd is not managing this port.
    let external = network
        .as_ref()
        .map_or(true, |text| network_references_interface(text, iface));
    match change(
        selected,
        net(bridge).join("bridge").is_dir(),
        current.as_deref(),
        bridge,
        owned,
        external,
    ) {
        Change::Conflict => {
            return Err(io::Error::other(
                "membership is external or referenced by OpenWrt network configuration",
            ))
        }
        Change::Wait => {
            return Err(io::Error::other(format!(
                "waiting for Linux bridge {bridge}"
            )))
        }
        Change::Keep => {}
        action => {
            changed = true;
            let receipt = Path::new(RECEIPTS).join(iface);
            if action != Change::Detach {
                // Check storage and the target before making changes to a live port.
                fs::create_dir_all(RECEIPTS)?;
            }
            if master(iface) != current
                || current
                    .as_deref()
                    .is_some_and(|name| !owns_membership(iface, name))
            {
                return Err(io::Error::other(
                    "bridge membership changed during reconciliation",
                ));
            }
            if action == Change::Detach {
                link(&[iface, "nomaster"])?;
                let _ = fs::remove_file(receipt);
            } else {
                let port_index = index(iface)?;
                let bridge_index = index(bridge)?;
                let tmp = receipt.with_extension("new");
                fs::write(&tmp, "")?;
                let result = link(&[iface, "master", bridge]).and_then(|()| {
                    let identity = membership(iface, bridge)?;
                    if index(iface)? != port_index || index(bridge)? != bridge_index {
                        return Err(io::Error::other(
                            "bridge membership changed during attachment",
                        ));
                    }
                    fs::write(&tmp, identity)?;
                    fs::rename(&tmp, &receipt)
                });
                if result.is_err() {
                    let _ = fs::remove_file(tmp);
                }
                result?;
            }
        }
    }
    if selected && activate && !external && owns_membership(iface, bridge) {
        if bring_up(iface)? {
            changed = true;
        }
    }
    Ok(changed)
}

impl Downstream {
    fn ports(&self) -> impl Iterator<Item = (u8, &'static str)> + '_ {
        self.resources
            .downstream_interfaces
            .iter()
            .copied()
            .filter_map(|iface| {
                let number = iface.strip_prefix("fttr")?.parse::<u8>().ok()?;
                (self.verify_port)(iface, number).then_some((number, iface))
            })
    }

    fn reconcile(&self) -> io::Result<()> {
        self.reconcile_inner().map(|_| ())
    }

    fn reconcile_inner(&self) -> io::Result<bool> {
        let _lock = self
            .reconcile_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.ready.load(Ordering::Acquire) || self.stopping.load(Ordering::Acquire) {
            return Err(io::Error::other("downstream hardware is not ready"));
        }
        let mut changed = false;
        let mut port_errors = BTreeMap::new();
        let mut apply_error = prepare_management(self.resources)
            .err()
            .map(|e| e.to_string());
        let intent = self
            .intent
            .as_ref()
            .map_err(|e| io::Error::other(e.clone()))?;
        if !net(&intent.bridge).join("bridge").is_dir() && apply_error.is_none() {
            apply_error = Some(format!("waiting for Linux bridge {}", intent.bridge));
        }
        let network = fs::read_to_string("/etc/config/network");
        for (number, iface) in self.ports() {
            if !self.ready.load(Ordering::Acquire) || self.stopping.load(Ordering::Acquire) {
                break;
            }
            match apply_port(
                iface,
                intent.selects(number),
                &intent.bridge,
                &network,
                matches!(self.activation, PortActivation::BridgeService),
            ) {
                Ok(port_changed) => changed |= port_changed,
                Err(error) => {
                    port_errors.insert(iface, error.to_string());
                }
            }
        }
        let result = apply_error.clone().or_else(|| {
            port_errors
                .first_key_value()
                .map(|(iface, e)| format!("{iface}: {e}"))
        });
        *self.errors.lock().unwrap_or_else(|e| e.into_inner()) = (apply_error, port_errors);
        result.map_or(Ok(changed), |e| Err(io::Error::other(e)))
    }

    fn status(&self) -> DownstreamStatus {
        let saved = load_intent();
        let intent = self.intent.as_ref().ok();
        let (apply_error, errors) = self
            .errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let network = fs::read_to_string("/etc/config/network");
        DownstreamStatus {
            bridge: intent.map_or_else(String::new, |i| i.bridge.clone()),
            bridge_ports: intent.and_then(|i| i.bridge_ports),
            bridge_available: intent.is_some_and(|i| net(&i.bridge).join("bridge").is_dir()),
            pending_restart: saved != self.intent,
            config_error: saved.err().or_else(|| self.intent.as_ref().err().cloned()),
            apply_error,
            ports: self
                .ports()
                .map(|(number, iface)| {
                    let master = master(iface);
                    DownstreamPort {
                        number,
                        interface: iface.into(),
                        selected: intent.is_some_and(|i| i.selects(number)),
                        managed: master
                            .as_deref()
                            .is_some_and(|name| owns_membership(iface, name))
                            && network
                                .as_ref()
                                .is_ok_and(|text| !network_references_interface(text, iface)),
                        master,
                        error: errors.get(iface).cloned(),
                    }
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downstream_config_is_platform_independent_and_ignores_npu_bridge() {
        let npu = "config offload 'offload'\noption bridge 'br-npu'\n";
        let defaults = Intent::from_view(&config::View::parse(npu).unwrap()).unwrap();
        assert_eq!(defaults.bridge, "br-lan");
        assert!(defaults.selects(128));

        let text = format!("{npu}config downstream 'downstream'\noption bridge 'br-fttr'\noption bridge_ports '4'\n");
        let intent = Intent::from_view(&config::View::parse(&text).unwrap()).unwrap();
        assert_eq!(intent.bridge, "br-fttr");
        assert!(intent.selects(4));
        assert!(!intent.selects(5));
    }

    #[test]
    fn invalid_common_config_does_not_silently_fall_back() {
        for text in [
            "config downstream 'other'",
            "config downstream 'downstream'\noption bridge '../br-lan'",
            "config downstream 'downstream'\noption bridge_ports '0'",
            "config downstream 'downstream'\noption bridge_ports '129'",
            "config downstream 'downstream'\nlist bridge 'br-lan'",
            "config downstream 'downstream'\noption bridge 'br-a'\noption bridge 'br-b'",
            "config downstream 'downstream'\noption unknown '1'",
        ] {
            assert!(Intent::from_view(&config::View::parse(text).unwrap()).is_err());
        }
    }

    #[test]
    fn bridge_reconciliation_waits_and_never_adopts_external_memberships() {
        let target = "br-new";
        let old = Some("br-old");
        assert_eq!(
            change(true, false, None, target, false, false),
            Change::Wait
        );
        assert_eq!(change(true, false, old, target, true, false), Change::Wait);
        assert_eq!(
            change(true, true, None, target, false, false),
            Change::Attach
        );
        assert_eq!(change(true, true, old, target, true, false), Change::Move);
        assert_eq!(
            change(false, true, old, target, true, false),
            Change::Detach
        );
        assert_eq!(
            change(true, true, old, target, false, false),
            Change::Conflict
        );
        assert_eq!(
            change(false, true, old, target, true, true),
            Change::Conflict
        );
        assert_eq!(
            change(true, true, None, target, false, true),
            Change::Conflict
        );
        assert_eq!(
            change(true, true, Some(target), target, false, true),
            Change::Keep
        );
    }
}
