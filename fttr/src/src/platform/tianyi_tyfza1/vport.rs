//! Per-ONU 802.1Q interfaces over `fttr0`. UMM1001M uses a single
//! GEM tag (256 + slot), Pango uses 319 - slot and Cane Gen2 adds
//! an inner C-TAG 43 below the GEM tag. All expose `fttr1..fttr16`.
use super::{
    fpga::{self, FpgaGeneration},
    RESOURCES,
};
use crate::platform::openwrt::command::{run_ip_batch, run_sync};
use crate::platform::openwrt::network::remove_downstream_receipts;
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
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
const FW4_STATE_PATH: &str = "/var/run/fw4.state";

static VPORT_LOCK: Mutex<()> = Mutex::new(());
static FLOWTABLE_SYNC: Mutex<FlowtableSyncState> = Mutex::new(FlowtableSyncState::Unchecked);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fw4StateStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlowtableSyncState {
    Unchecked,
    PendingConfirm(Option<Fw4StateStamp>),
    Settled(Option<Fw4StateStamp>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FlowtableSpec {
    has_iface: bool,
    offload: bool,
    counter: bool,
    hook_line: String,
}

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
        FpgaGeneration::Umm1001mAsic => (NNI_IFACE.to_string(), outer_vid(slot)),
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

fn fw4_state_stamp() -> Option<Fw4StateStamp> {
    let meta = fs::metadata(FW4_STATE_PATH).ok()?;
    Some(Fw4StateStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    })
}

fn next_flowtable_sync(
    state: FlowtableSyncState,
    current: Option<Fw4StateStamp>,
) -> (bool, FlowtableSyncState) {
    match state {
        FlowtableSyncState::Settled(prev) if prev == current => (false, state),
        FlowtableSyncState::PendingConfirm(prev) if prev == current => {
            (true, FlowtableSyncState::Settled(current))
        }
        _ => (true, FlowtableSyncState::PendingConfirm(current)),
    }
}

fn parse_fw4_flowtable(output: &str, iface: &str) -> Option<FlowtableSpec> {
    let mut in_ft = false;
    let mut in_devices = false;
    let mut has_iface = false;
    let mut offload = false;
    let mut counter = false;
    let mut hook_line = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if !in_ft {
            if line.starts_with("flowtable ft") && line.contains('{') {
                in_ft = true;
            }
            continue;
        }
        if !in_devices && line == "}" {
            break;
        }
        if in_devices || line.starts_with("devices") {
            let chunk = if in_devices {
                line
            } else if let Some((_, after_brace)) = line.split_once('{') {
                in_devices = true;
                after_brace
            } else {
                continue;
            };
            let (body, closed) = match chunk.split_once('}') {
                Some((before, _)) => (before, true),
                None => (chunk, false),
            };
            if body
                .split([',', ' ', '\t'])
                .any(|tok| tok.trim_matches(|c: char| matches!(c, '"' | ';' | '{' | '}')) == iface)
            {
                has_iface = true;
            }
            if closed {
                in_devices = false;
            }
            continue;
        }
        let trimmed = line.trim_end_matches(';').trim();
        if trimmed.starts_with("hook ")
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
        {
            hook_line = Some(trimmed.to_string());
        } else if let Some(rest) = trimmed.strip_prefix("flags ") {
            if rest
                .split([',', ' ', '\t'])
                .any(|flag| flag.trim() == "offload")
            {
                offload = true;
            }
        } else if trimmed == "counter" {
            counter = true;
        }
    }

    Some(FlowtableSpec {
        has_iface,
        offload,
        counter,
        hook_line: hook_line?,
    })
}

fn build_add_flowtable_spec(spec: &FlowtableSpec, iface: &str) -> String {
    let mut parts = vec![spec.hook_line.clone(), format!("devices = {{ {iface} }}")];
    if spec.counter {
        parts.push("counter".to_string());
    }
    if spec.offload {
        parts.push("flags offload".to_string());
    }
    format!("{{ {}; }}", parts.join("; "))
}

fn sync_nni_flowtable_once() {
    if !Path::new(&format!("/sys/class/net/{NNI_IFACE}")).exists() {
        return;
    }
    let Ok(listing) = run_sync(
        "nft",
        &["list", "flowtable", "inet", "fw4", "ft"],
        COMMAND_TIMEOUT,
    ) else {
        // Flowtable inet fw4 ft is absent (flow_offloading disabled or fw4 not started yet).
        return;
    };
    let Some(spec) = parse_fw4_flowtable(&listing, NNI_IFACE) else {
        return;
    };
    if spec.has_iface {
        return;
    }
    let add_spec = build_add_flowtable_spec(&spec, NNI_IFACE);
    match run_sync(
        "nft",
        &["add", "flowtable", "inet", "fw4", "ft", &add_spec],
        COMMAND_TIMEOUT,
    ) {
        Ok(_) => {
            let mode = if spec.offload {
                "RTL9617C hardware offload"
            } else {
                "software offload"
            };
            println!("[+] Bound {NNI_IFACE} to fw4 flowtable ({mode}).");
        }
        Err(error) => {
            eprintln!("[!] Failed to bind {NNI_IFACE} to fw4 flowtable: {error}");
        }
    }
}

/// Ensures native Port 6 `fttr0` is bound to OpenWrt's `inet fw4 ft` flowtable
/// when firewall flow offloading is active.
///
/// At cold boot `S19firewall` runs before `S80fttr` creates `fttr1..fttr16` and
/// attaches them to `br-lan`, so `fw4`'s `resolve_lower_devices()` omits `fttr0`
/// from `flowtable ft`. On RTL9617C, leaving `fttr0` unbound (`port->bindings == 0`)
/// prevents hardware L2 bridge and L3FE flow offload for `lan <-> fttr` traffic.
/// Binding `fttr0` additively preserves the existing flowtable flags and active flows.
pub fn ensure_nni_flowtable_offload() {
    let stamp = fw4_state_stamp();
    sync_nni_flowtable_once();
    let mut guard = FLOWTABLE_SYNC.lock().unwrap_or_else(|e| e.into_inner());
    *guard = FlowtableSyncState::PendingConfirm(stamp);
}

/// Re-checks `inet fw4 ft` only when `/var/run/fw4.state` changes (e.g. after
/// `fw4 reload` or a `network reload` race before `fttr1..fttr16` re-join `br-lan`).
/// Steady-state cost is a single `stat(2)` call with zero subprocess spawns.
pub fn reconcile_nni_flowtable_offload() {
    let current = fw4_state_stamp();
    let should_sync = {
        let mut guard = FLOWTABLE_SYNC.lock().unwrap_or_else(|e| e.into_inner());
        let (run, next) = next_flowtable_sync(*guard, current);
        *guard = next;
        run
    };
    if should_sync {
        sync_nni_flowtable_once();
    }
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

fn read_proc_vlan_or_conflict(iface: &str, parent: &str, vid: u16) -> io::Result<String> {
    match fs::read_to_string(format!("/proc/net/vlan/{iface}")) {
        Ok(vlan) => Ok(vlan),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{iface} conflicts with expected {parent} VLAN {vid}"),
        )),
        Err(error) => Err(error),
    }
}

fn verify_existing_inner(iface: &str, parent: &str, vid: u16) -> io::Result<()> {
    let vlan = read_proc_vlan_or_conflict(iface, parent, vid)?;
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

fn remove_legacy_outer(outer: &str, vid: u16) -> io::Result<()> {
    let vlan = read_proc_vlan_or_conflict(outer, NNI_IFACE, vid)?;
    let sys = format!("/sys/class/net/{outer}");
    let alias = fs::read_to_string(format!("{sys}/ifalias"))?;
    if !matching_proc_vlan(&vlan, outer, NNI_IFACE, vid) || !alias.trim().is_empty() {
        return Err(io::Error::other(format!(
            "unexpected GEM interface {outer}"
        )));
    }
    for entry in fs::read_dir(sys)? {
        let name = entry?.file_name();
        if name == "master" || name.as_encoded_bytes().starts_with(b"upper_") {
            return Err(io::Error::other(format!("shared GEM interface {outer}")));
        }
    }
    run_ip_link(&["del", outer])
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
/// - UMM1001M ASIC: single-tagged `fttr0` VID `256..=271`.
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
            let svid_num = outer_vid(entry.onu_id);
            let svid = svid_num.to_string();
            let outer_sys = format!("/sys/class/net/{outer}");
            if Path::new(&outer_sys).exists() {
                let vlan = read_proc_vlan_or_conflict(&outer, NNI_IFACE, svid_num)?;
                if !matching_proc_vlan(&vlan, &outer, NNI_IFACE, svid_num) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{outer} conflicts with expected {NNI_IFACE} VLAN {svid}"),
                    ));
                }
            } else {
                run_ip_link(&[
                    "add", "link", NNI_IFACE, "name", &outer, "type", "vlan", "protocol", "802.1Q",
                    "id", &svid,
                ])?;
            }
            run_ip_link(&["set", &outer, "mtu", &outer_mtu, "up"])?;
        }

        let inner_sys = format!("/sys/class/net/{inner}");
        if Path::new(&inner_sys).exists() {
            if verify_existing_inner(inner, &expected_parent, expected_vid).is_err() {
                if is_fttrd_owned_vport(inner) {
                    // An in-place upgrade can leave an owned C-TAG on the
                    // GEM VLAN we now need as fttrN. Preserve shared parents.
                    let legacy = generation == FpgaGeneration::Umm1001mAsic
                        && verify_existing_inner(inner, &outer, INNER_CTAG_VID).is_ok();
                    let _ = run_ip_link(&["set", inner, "down"]);
                    run_ip_link(&["del", inner])?;
                    if legacy {
                        remove_legacy_outer(&outer, outer_vid(entry.onu_id))?;
                    }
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

pub fn remove_ports() -> io::Result<()> {
    let _guard = VPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let generation = fpga::active_generation();
    let mut commands = Vec::new();
    let mut deleted = Vec::new();
    for entry in RESOURCES.allocations {
        let Some(iface) = entry.interface else {
            continue;
        };
        if !Path::new(&format!("/sys/class/net/{iface}")).exists() {
            continue;
        }
        let (parent, vid) = expected_inner_binding(entry.onu_id, generation);
        if verify_existing_inner(iface, &parent, vid).is_ok() {
            commands.push(format!("link del dev {iface}"));
            deleted.push(iface);
        }
    }
    if generation == FpgaGeneration::CaneGen2 {
        for entry in RESOURCES.allocations {
            if entry.interface.is_none() {
                continue;
            }
            let outer = outer_iface_name(entry.onu_id);
            if !Path::new(&format!("/sys/class/net/{outer}")).exists() {
                continue;
            }
            let svid = outer_vid(entry.onu_id);
            if read_proc_vlan_or_conflict(&outer, NNI_IFACE, svid)
                .is_ok_and(|vlan| matching_proc_vlan(&vlan, &outer, NNI_IFACE, svid))
            {
                commands.push(format!("link del dev {outer}"));
            }
        }
    }
    let result = run_ip_batch(&commands, COMMAND_TIMEOUT);
    remove_downstream_receipts(&deleted);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vlan_layout_by_generation() {
        use FpgaGeneration::{CaneGen2, PangoGen1, Umm1001mAsic};

        for slot in 0..16 {
            let vid = 256 + u16::from(slot);
            assert_eq!(
                expected_inner_binding(slot, Umm1001mAsic),
                (NNI_IFACE.to_string(), vid)
            );
            assert_eq!(
                expected_inner_binding(slot, PangoGen1),
                (NNI_IFACE.to_string(), 319 - u16::from(slot))
            );
            assert_eq!(
                expected_inner_binding(slot, CaneGen2),
                (outer_iface_name(slot), 43)
            );
        }
    }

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

    #[test]
    fn fw4_flowtable_parser_detects_missing_nni_and_preserves_flags() {
        let missing = "\
table inet fw4 {
\tflowtable ft {
\t\thook ingress priority filter
\t\tdevices = { \"lan1\", \"lan2\", \"lan3\", \"lan4\", \"phy0-ap0\", \"phy1-ap0\" }
\t\tflags offload
\t\tcounter
\t}
}
";
        let spec = parse_fw4_flowtable(missing, "fttr0").expect("valid flowtable");
        assert!(!spec.has_iface);
        assert!(spec.offload);
        assert!(spec.counter);
        assert_eq!(spec.hook_line, "hook ingress priority filter");
        assert_eq!(
            build_add_flowtable_spec(&spec, "fttr0"),
            "{ hook ingress priority filter; devices = { fttr0 }; counter; flags offload; }"
        );
    }

    #[test]
    fn fw4_flowtable_parser_matches_exact_iface_and_multiline_devices() {
        let subif_only = "\
table inet fw4 {
\tflowtable ft {
\t\thook ingress priority 0
\t\tdevices = {
\t\t\t\"fttr0.256\",
\t\t\tlan1
\t\t}
\t}
}
";
        let spec = parse_fw4_flowtable(subif_only, "fttr0").expect("valid flowtable");
        assert!(!spec.has_iface);
        assert!(!spec.offload);
        assert!(!spec.counter);
        assert_eq!(
            build_add_flowtable_spec(&spec, "fttr0"),
            "{ hook ingress priority 0; devices = { fttr0 }; }"
        );

        let present = "\
table inet fw4 {
\tflowtable ft {
\t\thook ingress priority filter
\t\tdevices = { \"fttr0\", \"lan1\" }
\t\tflags offload
\t}
}
";
        let spec = parse_fw4_flowtable(present, "fttr0").expect("valid flowtable");
        assert!(spec.has_iface);
        assert!(spec.offload);
        assert!(!spec.counter);
    }

    #[test]
    fn fw4_sync_state_machine_confirms_once_then_settles() {
        let stamp_a = Some(Fw4StateStamp {
            dev: 1,
            ino: 100,
            mtime_sec: 10,
            mtime_nsec: 0,
        });
        let stamp_b = Some(Fw4StateStamp {
            dev: 1,
            ino: 101,
            mtime_sec: 20,
            mtime_nsec: 0,
        });

        let (run, state) = next_flowtable_sync(FlowtableSyncState::Unchecked, stamp_a);
        assert!(run);
        assert_eq!(state, FlowtableSyncState::PendingConfirm(stamp_a));

        let (run, state) = next_flowtable_sync(state, stamp_a);
        assert!(run);
        assert_eq!(state, FlowtableSyncState::Settled(stamp_a));

        // Steady state: zero subprocesses while fw4.state is unchanged.
        let (run, state) = next_flowtable_sync(state, stamp_a);
        assert!(!run);
        assert_eq!(state, FlowtableSyncState::Settled(stamp_a));

        // fw4 reload replaces fw4.state -> triggers immediate check + 1 confirmation tick.
        let (run, state) = next_flowtable_sync(state, stamp_b);
        assert!(run);
        assert_eq!(state, FlowtableSyncState::PendingConfirm(stamp_b));

        let (run, state) = next_flowtable_sync(state, stamp_b);
        assert!(run);
        assert_eq!(state, FlowtableSyncState::Settled(stamp_b));
    }
}
