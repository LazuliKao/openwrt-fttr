//! Per-ONU double-tagged 802.1Q VPORT subinterfaces over native `fttr0`.
//!
//! Cane 2.5G FPGA bridges each ONU slot `s` (`0..=15`) using:
//! - Outer 802.1Q S-TAG = `256 + s` (`0x8100`, matching GEM-ID `256 + s`),
//! - Inner 802.1Q C-TAG = `43` (`0x8100`), exposed as Linux netdev `fttr{s+1}`.
//!
//! Naming the inner business netdev `fttr1..fttr16` keeps 100% wire parity with
//! Cane FPGA while integrating seamlessly with `openwrt-fttr`'s downstream
//! bridge manager (`br-lan`), `PortGate` carrier gating, and LuCI port tables.
use super::{
    fpga::{self, FpgaGeneration},
    RESOURCES,
};
use crate::platform::openwrt::command::run_sync;
use std::{
    fs, io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub const NNI_IFACE: &str = "fttr0";
pub const NNI_MTU: u16 = 1508;
pub const OUTER_MTU: u16 = 1504;
pub const INNER_MTU: u16 = 1500;
pub const INNER_CTAG_VID: u16 = 43;
const PORT_ALIAS: &str = "fttrd:tyfza1-vport";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

static VPORT_LOCK: Mutex<()> = Mutex::new(());

fn run_ip_link(args: &[&str]) -> io::Result<()> {
    let mut cmd = vec!["link"];
    cmd.extend_from_slice(args);
    run_sync("ip", &cmd, COMMAND_TIMEOUT)
        .map(|_| ())
        .map_err(|error| {
            io::Error::new(error.kind(), format!("ip link {}: {error}", args.join(" ")))
        })
}

pub fn outer_iface_name(slot: u8) -> String {
    format!("{NNI_IFACE}.{}", 256u16 + u16::from(slot))
}

pub fn outer_vid(slot: u8) -> u16 {
    256u16 + u16::from(slot)
}

/// Pango P2GL Gen1 (`0x23091441`) single-tagged 802.1Q VLAN ID on `fttr0` for
/// logical slot `0..15` (`hw_slot = 63..=48`, VID = `319..=304`).
pub const fn pango_vid(slot: u8) -> u16 {
    256u16 + fpga::hw_slot_for(FpgaGeneration::PangoGen1, slot) as u16
}

fn expected_inner_binding(slot: u8, generation: FpgaGeneration) -> (String, u16) {
    match generation {
        FpgaGeneration::PangoGen1 => (NNI_IFACE.to_string(), pango_vid(slot)),
        FpgaGeneration::CaneGen2 => (outer_iface_name(slot), INNER_CTAG_VID),
    }
}

/// Brings `fttr0` down before Cane FPGA WTG SerDes reconfiguration so the
/// subsequent `bring_nni_up()` triggers kernel Port 6 SerDes + XGE6 MAC resync.
pub fn bring_nni_down() -> io::Result<()> {
    let _guard = VPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !Path::new(&format!("/sys/class/net/{NNI_IFACE}")).exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("native Port 6 interface {NNI_IFACE} is missing (check DTS port@6)"),
        ));
    }
    run_ip_link(&["set", NNI_IFACE, "down"])
}

/// Brings `fttr0` up with MTU 1508 (triggers RTL9617C kernel `fixed-link` Port 6
/// SerDes + XGE6 MAC + SDS indirect RX resync) and waits for carrier.
pub fn bring_nni_up(stopping: &AtomicBool) -> io::Result<()> {
    let _guard = VPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mtu = NNI_MTU.to_string();
    run_ip_link(&["set", NNI_IFACE, "mtu", &mtu, "up"])?;
    let carrier_path = format!("/sys/class/net/{NNI_IFACE}/carrier");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !stopping.load(Ordering::Acquire) {
        if fs::read_to_string(&carrier_path).is_ok_and(|val| val.trim() == "1") {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    if stopping.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "stopping"));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("{NNI_IFACE} carrier did not come up within 5s"),
    ))
}

fn matching_proc_vlan(vlan: &str, iface: &str, parent: &str, vid: u16) -> bool {
    let expected_vid = vid.to_string();
    let has_header = vlan.lines().next().is_some_and(|line| {
        let tokens: Vec<_> = line.split_whitespace().collect();
        tokens.first() == Some(&iface)
            && tokens
                .windows(2)
                .any(|w| w[0] == "VID:" && w[1] == expected_vid)
    });
    let has_parent = vlan
        .lines()
        .any(|line| line.trim() == format!("Device: {parent}"));
    has_header && has_parent
}

fn verify_existing_inner(iface: &str, parent: &str, vid: u16) -> io::Result<()> {
    let vlan = fs::read_to_string(format!("/proc/net/vlan/{iface}"))?;
    let alias = fs::read_to_string(format!("/sys/class/net/{iface}/ifalias"))?;
    if alias.trim() == PORT_ALIAS && matching_proc_vlan(&vlan, iface, parent, vid) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{iface} conflicts with expected {parent} VLAN {vid}"),
        ))
    }
}

fn is_fttrd_owned_vport(iface: &str) -> bool {
    fs::read_to_string(format!("/sys/class/net/{iface}/ifalias"))
        .is_ok_and(|alias| alias.trim() == PORT_ALIAS)
}

pub(super) fn is_downstream_port(iface: &str, number: u8) -> bool {
    let Some(slot) = number.checked_sub(1) else {
        return false;
    };
    if slot >= super::fpga::MAX_SLOTS {
        return false;
    }
    let (parent, vid) = expected_inner_binding(slot, fpga::active_generation());
    verify_existing_inner(iface, &parent, vid).is_ok()
}

/// Ensures `fttr1..fttr16` exist over `fttr0` using the active FPGA generation's
/// 802.1Q VLAN layout, leaving `fttr1..fttr16` administratively DOWN until
/// `PortGate` verifies OMCI:
/// - Cane Gen2 (`0x24022300+`): double-tagged `fttr0.{256..271}` + C-TAG `43`.
/// - Pango P2GL Gen1 (`0x23xxxxxx`): single-tagged `fttr0` VID `319..=304`.
pub fn prepare_ports(stopping: &AtomicBool, generation: FpgaGeneration) -> io::Result<()> {
    let _guard = VPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let outer_mtu = OUTER_MTU.to_string();
    let inner_mtu = INNER_MTU.to_string();

    for entry in RESOURCES.allocations {
        if stopping.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopping"));
        }
        let Some(inner) = entry.interface else {
            continue;
        };
        let (expected_parent, expected_vid) = expected_inner_binding(entry.onu_id, generation);
        let expected_vid_str = expected_vid.to_string();
        let outer = outer_iface_name(entry.onu_id);

        if generation == FpgaGeneration::CaneGen2 {
            let svid = outer_vid(entry.onu_id).to_string();
            let outer_sys = format!("/sys/class/net/{outer}");
            if Path::new(&outer_sys).exists() {
                let vlan = fs::read_to_string(format!("/proc/net/vlan/{outer}"))?;
                if !matching_proc_vlan(&vlan, &outer, NNI_IFACE, outer_vid(entry.onu_id)) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{outer} conflicts with expected {NNI_IFACE} VLAN {svid}"),
                    ));
                }
            } else {
                run_ip_link(&[
                    "add", "link", NNI_IFACE, "name", &outer, "type", "vlan", "protocol",
                    "802.1Q", "id", &svid,
                ])?;
            }
            run_ip_link(&["set", &outer, "mtu", &outer_mtu, "up"])?;
        }

        let inner_sys = format!("/sys/class/net/{inner}");
        if Path::new(&inner_sys).exists() {
            if verify_existing_inner(inner, &expected_parent, expected_vid).is_err() {
                if is_fttrd_owned_vport(inner) {
                    // Replace a stale fttrd-owned VPORT left over from a different
                    // FPGA generation (e.g. Gen2 double-tag -> Gen1 single-tag).
                    let _ = run_ip_link(&["set", inner, "down"]);
                    run_ip_link(&["del", inner])?;
                } else {
                    verify_existing_inner(inner, &expected_parent, expected_vid)?;
                }
            }
        }
        if !Path::new(&inner_sys).exists() {
            run_ip_link(&[
                "add",
                "link",
                &expected_parent,
                "name",
                inner,
                "type",
                "vlan",
                "protocol",
                "802.1Q",
                "id",
                &expected_vid_str,
            ])?;
            run_ip_link(&["set", inner, "alias", PORT_ALIAS])?;
        }
        run_ip_link(&["set", inner, "mtu", &inner_mtu, "down"])?;

        if generation == FpgaGeneration::PangoGen1
            && Path::new(&format!("/sys/class/net/{outer}")).exists()
        {
            let _ = run_ip_link(&["del", &outer]);
        }
    }
    Ok(())
}

pub fn set_port_up(onu_id: u8, up: bool) -> io::Result<()> {
    let _guard = VPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let iface = RESOURCES
        .interface(onu_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unknown ONU slot"))?;
    let (parent, vid) = expected_inner_binding(onu_id, fpga::active_generation());
    if !Path::new(&format!("/sys/class/net/{iface}")).exists() {
        if !up {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("VPORT {iface} is missing"),
        ));
    }
    verify_existing_inner(iface, &parent, vid)?;
    run_ip_link(&["set", iface, if up { "up" } else { "down" }])
}

pub fn bring_all_ports_down() -> io::Result<()> {
    let _guard = VPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let generation = fpga::active_generation();
    let mut errors = Vec::new();
    for entry in RESOURCES.allocations {
        let Some(iface) = entry.interface else {
            continue;
        };
        if !Path::new(&format!("/sys/class/net/{iface}")).exists() {
            continue;
        }
        let (parent, vid) = expected_inner_binding(entry.onu_id, generation);
        if verify_existing_inner(iface, &parent, vid).is_err() {
            continue;
        }
        if let Err(error) = run_ip_link(&["set", iface, "down"]) {
            errors.push(format!("{iface}: {error}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(errors.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outer_vlan_naming_matches_cane_gem_ids() {
        assert_eq!(outer_iface_name(0), "fttr0.256");
        assert_eq!(outer_vid(0), 256);
        assert_eq!(outer_iface_name(15), "fttr0.271");
        assert_eq!(outer_vid(15), 271);
        assert_eq!(pango_vid(0), 319);
        assert_eq!(pango_vid(15), 304);
    }

    #[test]
    fn proc_vlan_parser_matches_exact_parent_and_vid() {
        let sample = "fttr1  VID: 43\t REORDER_HDR: 1  dev->priv_flags: 1021\nDevice: fttr0.256\n";
        assert!(matching_proc_vlan(sample, "fttr1", "fttr0.256", 43));
        assert!(!matching_proc_vlan(sample, "fttr1", "fttr0.257", 43));
        assert!(!matching_proc_vlan(sample, "fttr1", "fttr0.256", 46));
    }
}
