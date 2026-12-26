//! Cane 2.5G GPON FTTR FPGA ioctl client and hardware register sequences.
//!
//! Talks strictly to `/dev/fpga_mdio` provided by the open-source
//! `tyfza1-cane-fpga` kernel module (no `/dev/mem`, no sysfs GPIO).
use crate::ploam::PloamFrame;
use fttr_api::{FpgaCounterDescriptor, FpgaDiagnosticRequest, FpgaGrant, FpgaOnu, FpgaSnapshot};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::io::AsRawFd,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU8, Ordering},
    thread,
    time::{Duration, Instant},
    time::{SystemTime, UNIX_EPOCH},
};

pub const DEVICE_PATH: &str = "/dev/fpga_mdio";
pub const EXPECTED_VERSION: u32 = 0x2402_2300;
pub const GEN2_MIN_VERSION: u32 = 0x2400_0000;
pub const REG_ASIC_CHIP_ID: u32 = 0x00c0_0044;
pub const ASIC_CHIP_ID_UMM1001M: u32 = 0x9690;
pub const MAX_SLOTS: u8 = 16;
pub const PANGO_GEN1_MAX_HW_SLOT: u8 = 63;

/// Returns true when the Cane 2.5G FPGA version register (`0x0000_0000`) holds a
/// plausible loaded build timestamp (e.g. `0x2309_1441` or `0x2402_2300`) rather
/// than a dead/floating MDIO bus word.
pub const fn is_valid_version(version: u32) -> bool {
    version != 0 && version != u32::MAX && version != 0x0000_ffff && version != 0xffff_0000
}

/// Returns true when MDIO `0x00c0_0044[15:0]` matches the UMM1001M hardwired
/// FTTR mini-OLT ASIC (`0x9690`, stock `drv_get_miniolt_chiptype() == 3`).
pub const fn is_umm1001m_chip_id(reg_val: u32) -> bool {
    (reg_val & 0xffff) == ASIC_CHIP_ID_UMM1001M
}

/// Returns true for Gen1 Pango P2GL / Xilinx A7 bitstreams (`0x23xxxxxx`) that
/// use direct-readback GPON SRAM (`0x40400`/`0x40800`), bitstream-managed SerDes,
/// and per-device `HW_OLTFPGA_CIPHERTEXT` authentication.
pub const fn is_pango_gen1_version(version: u32) -> bool {
    is_valid_version(version) && version < GEN2_MIN_VERSION
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FpgaGeneration {
    PangoGen1,
    CaneGen2,
    Umm1001mAsic,
}

impl FpgaGeneration {
    pub const fn hardware_type(self) -> &'static str {
        match self {
            Self::PangoGen1 => "pango_gen1_fpga",
            Self::CaneGen2 => "cane_gen2_fpga",
            Self::Umm1001mAsic => "umm1001m_asic",
        }
    }

    pub const fn hardware_label(self) -> &'static str {
        match self {
            Self::PangoGen1 => "Pango P2GL 2.5G FPGA",
            Self::CaneGen2 => "Cane 2.5G FPGA",
            Self::Umm1001mAsic => "UMM1001M 2.5G ASIC",
        }
    }

    pub const fn is_asic(self) -> bool {
        matches!(self, Self::Umm1001mAsic)
    }
}

static ACTIVE_GENERATION: AtomicU8 = AtomicU8::new(0);

pub fn set_active_generation(generation: FpgaGeneration) {
    let encoded = match generation {
        FpgaGeneration::PangoGen1 => 1,
        FpgaGeneration::CaneGen2 => 2,
        FpgaGeneration::Umm1001mAsic => 3,
    };
    ACTIVE_GENERATION.store(encoded, Ordering::Release);
}

fn board_indicates_asic() -> bool {
    if let Ok(board) = fs::read_to_string("/tmp/sysinfo/board_name") {
        let name = board.trim();
        if name == "tianyi,tyfza1-4ge-asic" || name == "tianyi,tyfza1-2p5g-asic" {
            return true;
        }
    }
    if let Ok(compat) = fs::read("/proc/device-tree/compatible") {
        if compat
            .split(|&b| b == 0)
            .any(|entry| entry == b"tianyi,tyfza1-4ge-asic" || entry == b"tianyi,tyfza1-2p5g-asic")
        {
            return true;
        }
    }
    false
}

/// Returns the detected OLT hardware generation when known (either already
/// cached by the runtime, probed from `/dev/fpga_mdio`, or indicated by an
/// `-asic` board compatible), or `None` if neither device nor board metadata
/// is present.
pub fn detected_generation() -> Option<FpgaGeneration> {
    match ACTIVE_GENERATION.load(Ordering::Acquire) {
        1 => Some(FpgaGeneration::PangoGen1),
        2 => Some(FpgaGeneration::CaneGen2),
        3 => Some(FpgaGeneration::Umm1001mAsic),
        _ => {
            if let Some(detected) = probe_loaded_generation() {
                set_active_generation(detected);
                Some(detected)
            } else if board_indicates_asic() {
                set_active_generation(FpgaGeneration::Umm1001mAsic);
                Some(FpgaGeneration::Umm1001mAsic)
            } else {
                None
            }
        }
    }
}

pub fn active_generation() -> FpgaGeneration {
    detected_generation().unwrap_or(FpgaGeneration::CaneGen2)
}

/// Reads a live FPGA/ASIC register and per-slot snapshot without modifying
/// any clear-on-read counters. Shared by the daemon and offline diagnostics.
pub fn read_fpga_snapshot<B: CaneBus>(
    request: &FpgaDiagnosticRequest,
    olt: &mut CaneOlt<B>,
) -> io::Result<FpgaSnapshot> {
    let slots = request.slots()?;
    let started = Instant::now();
    let started_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let mut raw_registers = BTreeMap::new();
    let generation = olt.detect_generation()?;
    let pango_gen1 = generation == FpgaGeneration::PangoGen1;
    let is_asic = generation == FpgaGeneration::Umm1001mAsic;
    let raw_version = olt.read_reg(REG_VERSION)?;
    let version = if is_asic && !is_valid_version(raw_version) {
        ASIC_CHIP_ID_UMM1001M
    } else {
        raw_version
    };
    raw_registers.insert("fpga_version".into(), version);

    for (name, addr) in [
        ("fpga_device", REG_FPGA_DEVICE),
        ("fpga_mode", REG_MODE),
        ("tx_disable", REG_TX_DISABLE),
        ("auth_status", 0x0000_005e),
        ("led_ctrl", REG_LED_CTRL),
        ("xgmac_ctrl", REG_XGMAC_CTRL),
        ("omci_mode", REG_OMCI_MODE),
        ("gpon_ctrl", REG_GPON_CTRL),
        ("ploam_rx_ptr", REG_PLOAM_RX_PTR),
    ] {
        raw_registers.insert(name.into(), olt.read_reg(addr)?);
    }
    if !pango_gen1 {
        for (name, addr) in [
            ("asic_chip_id", REG_ASIC_CHIP_ID),
            ("wtg_serdes_sts", 0x00c0_8008),
            ("pon_serdes_sts", 0x00c0_c5c0),
        ] {
            raw_registers.insert(name.into(), olt.read_reg(addr)?);
        }
    }

    let mut counters = BTreeMap::new();
    let mut counter_descriptors = Vec::new();
    let mut onus = Vec::with_capacity(slots.len());
    for slot in slots {
        let hw_slot = hw_slot_for(generation, slot);
        let st_base = REG_SLOT_STATE_BASE + u32::from(hw_slot) * 4;
        let up_st = olt.read_reg(st_base + 3)?;
        let eqd = olt.read_reg(st_base + 2)?;
        let (mgmt_raw, biz_raw) = if pango_gen1 {
            let dba_base = REG_PANGO_DBA_BASE + u32::from(hw_slot) * 2;
            (olt.read_reg(dba_base)?, olt.read_reg(dba_base + 1)?)
        } else {
            let dba_base = REG_SLOT_DBA_BASE + (u32::from(hw_slot) << 5);
            (olt.read_reg(dba_base)?, olt.read_reg(dba_base + 4)?)
        };
        let (ds_gem, us_gem) = olt.read_slot_gem_diag(slot)?;
        let ds_key = format!("slot_{slot:02}_ds_gem");
        let us_key = format!("slot_{slot:02}_us_gem");
        let ds_addr = format!("0x{:08x}", REG_DS_GEM_BASE + u32::from(hw_slot));
        let us_addr = format!("0x{:08x}", REG_US_GEM_BASE + u32::from(hw_slot));
        counters.insert(ds_key.clone(), ds_gem);
        counters.insert(us_key.clone(), us_gem);
        raw_registers.insert(ds_addr.clone(), ds_gem);
        raw_registers.insert(us_addr.clone(), us_gem);
        counter_descriptors.push(FpgaCounterDescriptor {
            key: ds_key,
            label: format!("Slot {slot} DS GEM"),
            group: "gem".into(),
            address: ds_addr,
            width_bits: 32,
            scope: format!("slot:{slot}"),
        });
        counter_descriptors.push(FpgaCounterDescriptor {
            key: us_key,
            label: format!("Slot {slot} US GEM"),
            group: "gem".into(),
            address: us_addr,
            width_bits: 32,
            scope: format!("slot:{slot}"),
        });
        let status_word = if pango_gen1 || is_asic {
            ((up_st >> 16) & 0xffff) as u16
        } else {
            (up_st & 0xffff) as u16
        };
        onus.push(FpgaOnu {
            slot,
            generation: None,
            lob: status_word,
            bip: (eqd & 0xffff) as u16,
            management: FpgaGrant {
                bandwidth_raw: mgmt_raw,
                control_raw: up_st,
                enabled_bit28: mgmt_raw != 0,
                bandwidth: mgmt_raw & 0x000f_ffff,
                weight: 0,
            },
            business: FpgaGrant {
                bandwidth_raw: biz_raw,
                control_raw: ds_gem,
                enabled_bit28: biz_raw != 0,
                bandwidth: biz_raw & 0x000f_ffff,
                weight: 0,
            },
        });
    }

    let gpon_ctrl = raw_registers["gpon_ctrl"];
    let limitations = match generation {
        FpgaGeneration::PangoGen1 => "Pango P2GL Gen1 FPGA direct/indirect MDIO snapshot; lob holds slot status high 16 bits and bip holds EqD low 16 bits",
        FpgaGeneration::Umm1001mAsic => "UMM1001M FTTR OLT ASIC direct/indirect MDIO snapshot; lob holds slot status high 16 bits and bip holds EqD low 16 bits",
        FpgaGeneration::CaneGen2 => "Cane 2.5G Gen2 FPGA direct/indirect MDIO snapshot; lob holds slot status low 16 bits and bip holds EqD low 16 bits",
    };
    Ok(FpgaSnapshot {
        schema_version: 2,
        source_sha256: crate::sha256_hex(&version.to_be_bytes()),
        limitations: limitations.into(),
        started_unix_ms,
        read_duration_us: started.elapsed().as_micros() as u64,
        started_monotonic_ms: None,
        daemon_instance: None,
        hardware_epoch: Some(format!("0x{version:08x}")),
        main_bandwidth_raw: gpon_ctrl,
        main_bandwidth_enabled: if pango_gen1 {
            (gpon_ctrl & 0x3) == 0x3
        } else {
            (gpon_ctrl & 0x4) != 0
        },
        onus,
        counters,
        counter_descriptors,
        raw_registers,
    })
}

pub fn probe_loaded_generation() -> Option<FpgaGeneration> {
    let dev = CaneDevice::open().ok()?;
    let st = dev.status().ok()?;
    if (st.flags & STATUS_ASIC) != 0 {
        return Some(FpgaGeneration::Umm1001mAsic);
    }
    if (st.flags & STATUS_DONE) == 0 || !is_valid_version(st.fpga_version) {
        return None;
    }
    Some(if is_pango_gen1_version(st.fpga_version) {
        FpgaGeneration::PangoGen1
    } else {
        FpgaGeneration::CaneGen2
    })
}

/// Maps logical slot `0..15` to the FPGA/ASIC hardware ONU slot index.
///
/// - Cane Gen2 (`0x2402_2300+`) and UMM1001M ASIC (`0x9690`): ascending `0..=15` (`hw_slot = slot`).
/// - Pango P2GL Gen1 (`0x23xxxxxx`): descending `63..=48` (`hw_slot = 63 - slot`),
///   matching stock `fpga_onu_state_polling` (`0x3f` down to `0`) and
///   `EXTERNAL_SWITCH_PVID_START = 304` (`256 + 48 ..= 256 + 63`).
pub const fn hw_slot_for(generation: FpgaGeneration, logical_slot: u8) -> u8 {
    match generation {
        FpgaGeneration::PangoGen1 => PANGO_GEN1_MAX_HW_SLOT.saturating_sub(logical_slot),
        FpgaGeneration::CaneGen2 | FpgaGeneration::Umm1001mAsic => logical_slot,
    }
}

/// Inverse of [`hw_slot_for`]: maps a hardware ONU-ID back to logical slot `0..15`.
pub const fn logical_slot_for(generation: FpgaGeneration, hw_slot: u8) -> Option<u8> {
    let logical = match generation {
        FpgaGeneration::PangoGen1 => {
            if hw_slot > PANGO_GEN1_MAX_HW_SLOT {
                return None;
            }
            PANGO_GEN1_MAX_HW_SLOT - hw_slot
        }
        FpgaGeneration::CaneGen2 | FpgaGeneration::Umm1001mAsic => hw_slot,
    };
    if logical < MAX_SLOTS {
        Some(logical)
    } else {
        None
    }
}

// Linux ioctl numbers matching `tyfza1-cane-fpga/src/cane-fpga-uapi.h`.
pub const IOC_READ: libc::c_ulong = 0xc008_4601;
pub const IOC_WRITE: libc::c_ulong = 0x4008_4602;
pub const IOC_GET_STATUS: libc::c_ulong = 0x8010_4603;
pub const IOC_RESET_PULSE: libc::c_ulong = 0x4010_4604;
pub const IOC_LOAD_BEGIN: libc::c_ulong = 0xc010_4605;
pub const IOC_LOAD_END: libc::c_ulong = 0x8010_4606;
pub const IOC_READ_CAL: libc::c_ulong = 0x8410_4607;

pub const STATUS_INIT_B: u32 = 1 << 0;
pub const STATUS_DONE: u32 = 1 << 1;
pub const STATUS_HAS_SPI: u32 = 1 << 2;
pub const STATUS_HAS_CAL_NVMEM: u32 = 1 << 3;
pub const STATUS_LOADING: u32 = 1 << 4;
pub const STATUS_ASIC: u32 = 1 << 5;

pub const LOAD_FORCE: u32 = 1 << 0;
pub const CAL_MAX_BYTES: usize = 1024;

// Core FPGA register map.
pub const REG_VERSION: u32 = 0x0000_0000;
pub const REG_FPGA_DEVICE: u32 = 0x0000_0003;
pub const REG_SOFT_RESET: u32 = 0x0000_0010;
pub const REG_MODE: u32 = 0x0000_0011;
pub const REG_TX_DISABLE: u32 = 0x0000_0020;
pub const REG_LED_CTRL: u32 = 0x0000_0080;
pub const REG_XGMAC_CTRL: u32 = 0x0001_0001;

pub const LED_IDLE: u32 = 0x0024_9249;
pub const LED_ONLINE_O5: u32 = 0x0020_9249;
// Gen1 Pango P2GL (`0x23xxxxxx`) `REG_LED_CTRL` (`0x80`) is a 9-bit active-high
// register with three 3-bit slots: WAG [2:0], LOS [5:3], PON [8:6]
// (`0=off, 1=on, 2=250ms, 3=500ms, 4=1s`). Stock `libponrelay.so`
// `drv_gpon_led_set(2, state)` mirrors the FTTR downlink PON state onto both
// `[8:6]` and `[5:3]`, writing `1` when any sub-ONU is registered and `0` when
// idle or suppressed by LED stealth mode.
pub const PANGO_LED_OFF: u32 = 0x0000_0000;
pub const PANGO_LED_ONLINE_O5: u32 = (1 << 6) | (1 << 3);

// OMCI Ethernet framer registers (Mode 0x13 = 64-byte EtherType 0x8888 frames).
pub const REG_OMCI_OLT_MAC_LO: u32 = 0x0003_0000;
pub const REG_OMCI_OLT_MAC_HI: u32 = 0x0003_0001;
pub const REG_OMCI_ONU_MAC_LO: u32 = 0x0003_0002;
pub const REG_OMCI_ONU_MAC_HI: u32 = 0x0003_0003;
pub const REG_OMCI_ETHERTYPE: u32 = 0x0003_0004;
pub const REG_OMCI_MODE: u32 = 0x0003_0005;

pub const REG_DS_GEM_BASE: u32 = 0x0003_1100;
pub const REG_US_GEM_BASE: u32 = 0x0003_2100;

// GPON MAC / PLOAM / DBA registers.
pub const REG_GPON_GUARD_TIME: u32 = 0x0004_0000;
pub const REG_GPON_PREAM_PRER: u32 = 0x0004_0001;
pub const REG_GPON_PREAM_LEN: u32 = 0x0004_0002;
pub const REG_GPON_DELIMITER: u32 = 0x0004_0003;
pub const REG_GPON_MAX_DIST: u32 = 0x0004_0004;
pub const REG_GPON_DISC_PERIOD: u32 = 0x0004_0005;
pub const REG_GPON_CTRL: u32 = 0x0004_0006;
pub const REG_PLOAM_TX_CTRL: u32 = 0x0004_0007;
pub const REG_PLOAM_TX_W0: u32 = 0x0004_0008;
pub const REG_PLOAM_TX_W1: u32 = 0x0004_0009;
pub const REG_PLOAM_TX_W2: u32 = 0x0004_000a;
pub const REG_UPLOAM_MASK: u32 = 0x0004_000c;
pub const REG_OPTICAL_RESET: u32 = 0x0004_0022;
pub const REG_PRBS_TESTMODE: u32 = 0x0004_0023;
pub const REG_GPON_DBA_UNLOCK: u32 = 0x0004_0024;
pub const REG_RSSI_TD_TW: u32 = 0x0004_0029;
pub const REG_SEED_CTRL: u32 = 0x0004_0060;
pub const REG_GPON_INTR_CLR: u32 = 0x0004_0060;
pub const REG_GPON_INTR_MASK: u32 = 0x0004_0064;
pub const REG_SEED_SRC: u32 = 0x0004_0068;
pub const REG_GPON_INTR_STS: u32 = 0x0004_0068;
pub const REG_PLOAM_RX_PTR: u32 = 0x0004_00f0;
pub const REG_PANGO_DBA_BASE: u32 = 0x0004_0400;
pub const REG_SLOT_STATE_BASE: u32 = 0x0004_0800;
pub const REG_PLOAM_RX_FIFO_BASE: u32 = 0x0004_0c00;
pub const REG_SLOT_DBA_BASE: u32 = 0x0004_1000;

pub const PANGO_DBA_HOLD_BIT: u32 = 1 << 16;
pub const PANGO_DBA_ACTIVE_BIT: u32 = 1 << 18;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CaneFpgaReg {
    pub addr: u32,
    pub val: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CaneFpgaStatus {
    pub flags: u32,
    pub fpga_version: u32,
    pub reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CaneFpgaResetPulse {
    pub low_ms: u32,
    pub settle_ms: u32,
    pub reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CaneFpgaLoadBegin {
    pub flags: u32,
    pub already_loaded: u32,
    pub fpga_version: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CaneFpgaLoadEnd {
    pub bytes_loaded: u32,
    pub fpga_version: u32,
    pub flags: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CaneFpgaCalibration {
    pub length: u32,
    pub reserved: [u32; 3],
    pub data: [u8; CAL_MAX_BYTES],
}

impl Default for CaneFpgaCalibration {
    fn default() -> Self {
        Self {
            length: 0,
            reserved: [0; 3],
            data: [0; CAL_MAX_BYTES],
        }
    }
}

/// Abstract Cane FPGA transport so all hardware init/runtime/optical logic is
/// unit-testable without real `/dev/fpga_mdio` hardware.
pub trait CaneBus: Send {
    fn read_reg(&mut self, addr: u32) -> io::Result<u32>;
    fn write_reg(&mut self, addr: u32, val: u32) -> io::Result<()>;
    fn reset_pulse(&mut self, low_ms: u32, settle_ms: u32) -> io::Result<()>;
    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// Live `/dev/fpga_mdio` character device handle.
pub struct CaneDevice {
    file: File,
}

impl CaneDevice {
    pub fn open() -> io::Result<Self> {
        Self::open_path(Path::new(DEVICE_PATH))
    }

    pub fn open_path(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self { file })
    }

    pub fn status(&self) -> io::Result<CaneFpgaStatus> {
        let mut status = CaneFpgaStatus::default();
        let ret = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_GET_STATUS as _, &mut status) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(status)
    }

    pub fn read_nvmem_calibration(&self) -> io::Result<Vec<u8>> {
        let mut cal = CaneFpgaCalibration::default();
        let ret = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_READ_CAL as _, &mut cal) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = usize::try_from(cal.length).unwrap_or(0).min(CAL_MAX_BYTES);
        Ok(cal.data[..len].to_vec())
    }

    /// Streams a bitstream from `reader` through DW-SPI0. When `force == false`
    /// and the FPGA is already loaded with `EXPECTED_VERSION`, returns `Ok(0)`
    /// immediately without disturbing pinmux or hardware state.
    pub fn load_bitstream_from_reader<R: Read>(
        &mut self,
        reader: &mut R,
        force: bool,
    ) -> io::Result<CaneFpgaLoadEnd> {
        let mut begin = CaneFpgaLoadBegin {
            flags: if force { LOAD_FORCE } else { 0 },
            already_loaded: 0,
            fpga_version: 0,
            reserved: 0,
        };
        let ret = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_LOAD_BEGIN as _, &mut begin) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        if begin.already_loaded != 0 {
            return Ok(CaneFpgaLoadEnd {
                bytes_loaded: 0,
                fpga_version: begin.fpga_version,
                flags: STATUS_DONE,
                reserved: 0,
            });
        }

        let mut buf = vec![0u8; 65536];
        let stream_result: io::Result<()> = (|| {
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                self.file.write_all(&buf[..n])?;
            }
            Ok(())
        })();
        if let Err(err) = stream_result {
            let mut end = CaneFpgaLoadEnd::default();
            let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_LOAD_END as _, &mut end) };
            return Err(err);
        }

        let mut end = CaneFpgaLoadEnd::default();
        let ret = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_LOAD_END as _, &mut end) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(end)
    }

    pub fn load_bitstream_path(&mut self, path: &Path, force: bool) -> io::Result<CaneFpgaLoadEnd> {
        let mut file = File::open(path)?;
        self.load_bitstream_from_reader(&mut file, force)
    }
}

impl CaneBus for CaneDevice {
    fn read_reg(&mut self, addr: u32) -> io::Result<u32> {
        let mut req = CaneFpgaReg { addr, val: 0 };
        let ret = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_READ as _, &mut req) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(req.val)
    }

    fn write_reg(&mut self, addr: u32, val: u32) -> io::Result<()> {
        let req = CaneFpgaReg { addr, val };
        let ret = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_WRITE as _, &req) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn reset_pulse(&mut self, low_ms: u32, settle_ms: u32) -> io::Result<()> {
        let req = CaneFpgaResetPulse {
            low_ms,
            settle_ms,
            reserved: [0; 2],
        };
        let ret = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_RESET_PULSE as _, &req) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlotObservation {
    pub slot: u8,
    pub online_o5: bool,
    pub raw_status: u32,
    pub vendor: [u8; 4],
    pub serial: [u8; 4],
    pub eqd: u32,
}

impl SlotObservation {
    pub fn has_serial(&self) -> bool {
        self.vendor != [0; 4] || self.serial != [0; 4]
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthSummary {
    pub version: u32,
    pub fpga_device: u32,
    pub pango_gen1: bool,
    pub generation: FpgaGeneration,
    pub status: u32,
    pub digest: [u32; 4],
    pub ciphertext_source: String,
}

impl Default for AuthSummary {
    fn default() -> Self {
        Self {
            version: 0,
            fpga_device: 0,
            pango_gen1: false,
            generation: FpgaGeneration::CaneGen2,
            status: 0,
            digest: [0; 4],
            ciphertext_source: String::new(),
        }
    }
}

// Default Cane Gen2 authentication key words (written to 0x57 down to 0x50).
// Gen1 Pango P2GL / Xilinx A7 bitstreams enforce a per-device key
// (`HW_OLTFPGA_CIPHERTEXT` in stock `ubi_Config/config_hs.xml`) bound to the
// FPGA's 96-bit CHIPID (`0x58..0x5b`); users supply their board's key via UCI
// `fttr.optical.fpga_ciphertext` or `/etc/fttr/fpga_ciphertext`.
const DEFAULT_AUTH_KEY_WORDS: [u32; 8] = [
    0xb3d7_f618,
    0x739c_a63b,
    0x0d50_153b,
    0x69a8_9c0e,
    0xb2e0_c2e2,
    0xd313_dae3,
    0x7bfa_9f2f,
    0x6d32_14e6,
];

const CIPHERTEXT_FILE_CANDIDATES: &[&str] = &[
    "/etc/fttr/fpga_ciphertext",
    "/etc/fttr/hw_oltfpga_ciphertext",
];

/// Fixed `rtl9617c-factory` layout slot for `FPGA_CIPHERTEXT` (`HW_OLTFPGA_CIPHERTEXT`).
pub const FACTORY_FPGA_CIPHERTEXT_OFFSET: u64 = 0x4c00;
pub const FACTORY_FPGA_CIPHERTEXT_CAPACITY: usize = 0x80;

/// Parses a NUL/`0xFF`-padded `FPGA_CIPHERTEXT` byte buffer from the factory
/// partition or NVMEM cell. Returns `None` when the slot is unprogrammed
/// (all `0xFF` / `0x00`).
pub fn parse_fpga_ciphertext_factory_bytes(raw: &[u8]) -> Option<io::Result<[u32; 8]>> {
    if raw.is_empty() || raw.iter().all(|&b| b == 0xff || b == 0x00) {
        return None;
    }
    let end = raw
        .iter()
        .position(|&b| b == 0x00 || b == 0xff)
        .unwrap_or(raw.len());
    let slice = &raw[..end];
    if slice.iter().all(|b| b.is_ascii_whitespace()) {
        return None;
    }
    match std::str::from_utf8(slice) {
        Ok(text) => Some(parse_fpga_ciphertext(text)),
        Err(err) => Some(Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("non-UTF-8 FPGA ciphertext in factory: {err}"),
        ))),
    }
}

fn load_fpga_ciphertext_from_nvmem() -> Option<([u32; 8], String)> {
    let devices = fs::read_dir("/sys/bus/nvmem/devices").ok()?;
    for dev in devices.flatten() {
        let cells_dir = dev.path().join("cells");
        let Ok(cells) = fs::read_dir(&cells_dir) else {
            continue;
        };
        for cell in cells.flatten() {
            let name = cell.file_name();
            if !name.to_string_lossy().starts_with("fpga-ciphertext@") {
                continue;
            }
            let path = cell.path();
            let Ok(raw) = fs::read(&path) else {
                continue;
            };
            if let Some(res) = parse_fpga_ciphertext_factory_bytes(&raw) {
                match res {
                    Ok(words) => return Some((words, format!("nvmem:{}", path.display()))),
                    Err(err) => {
                        eprintln!(
                            "[-] Ignoring invalid factory nvmem FPGA ciphertext {}: {err}",
                            path.display()
                        );
                    }
                }
            }
        }
    }
    None
}

fn find_factory_ubi_device() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/ubi").ok()?;
    for entry in entries.flatten() {
        let name_path = entry.path().join("name");
        if fs::read_to_string(&name_path).is_ok_and(|value| value.trim() == "factory") {
            let dev_path = Path::new("/dev").join(entry.file_name());
            if dev_path.exists() {
                return Some(dev_path);
            }
        }
    }
    None
}

fn load_fpga_ciphertext_from_factory_ubi() -> Option<([u32; 8], String)> {
    let dev_path = find_factory_ubi_device()?;
    let mut file = File::open(&dev_path).ok()?;
    file.seek(SeekFrom::Start(FACTORY_FPGA_CIPHERTEXT_OFFSET))
        .ok()?;
    let mut buf = [0xffu8; FACTORY_FPGA_CIPHERTEXT_CAPACITY];
    file.read_exact(&mut buf).ok()?;
    match parse_fpga_ciphertext_factory_bytes(&buf)? {
        Ok(words) => Some((
            words,
            format!(
                "factory:{}@0x{:x}",
                dev_path.display(),
                FACTORY_FPGA_CIPHERTEXT_OFFSET
            ),
        )),
        Err(err) => {
            eprintln!(
                "[-] Ignoring invalid factory UBI FPGA ciphertext {}@0x{:x}: {err}",
                dev_path.display(),
                FACTORY_FPGA_CIPHERTEXT_OFFSET
            );
            None
        }
    }
}

/// Parses a 256-bit `HW_OLTFPGA_CIPHERTEXT` string into 8 big-word-order 32-bit
/// values written to FPGA registers `0x57` down to `0x50`.
///
/// Accepts:
/// - 8 comma/whitespace/colon-separated hex words (with optional `0x` prefix),
///   matching stock `config_hs.xml` `HW_OLTFPGA_CIPHERTEXT` format;
/// - Optional leading `HW_OLTFPGA_CIPHERTEXT=` prefix;
/// - A single contiguous 64-hex-digit string.
pub fn parse_fpga_ciphertext(raw: &str) -> io::Result<[u32; 8]> {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty FPGA ciphertext"))?;
    let trimmed = line
        .strip_prefix("HW_OLTFPGA_CIPHERTEXT=")
        .unwrap_or(line)
        .trim()
        .trim_matches('"')
        .trim_matches('\'');

    let tokens: Vec<&str> = trimmed
        .split(|c: char| c == ',' || c == ':' || c == '-' || c.is_ascii_whitespace())
        .filter(|s| !s.is_empty())
        .collect();

    if tokens.len() == 8 {
        let mut words = [0u32; 8];
        for (idx, tok) in tokens.iter().enumerate() {
            let hex = tok
                .strip_prefix("0x")
                .or_else(|| tok.strip_prefix("0X"))
                .unwrap_or(tok);
            words[idx] = u32::from_str_radix(hex, 16).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid FPGA ciphertext word #{idx} ({tok:?}): {err}"),
                )
            })?;
        }
        return Ok(words);
    }

    let compact = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if compact.len() == 64 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut words = [0u32; 8];
        for (idx, slot) in words.iter_mut().enumerate() {
            let slice = &compact[idx * 8..(idx + 1) * 8];
            *slot = u32::from_str_radix(slice, 16).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid FPGA ciphertext word #{idx}: {err}"),
                )
            })?;
        }
        return Ok(words);
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "FPGA ciphertext must be 8 hex u32 words or 64 hex chars (got {} tokens)",
            tokens.len()
        ),
    ))
}

/// Loads a per-device 256-bit `HW_OLTFPGA_CIPHERTEXT` from UCI, `/etc/fttr/`,
/// the `factory` NVMEM cell (`fpga-ciphertext@4c00`), or the `factory` UBI
/// volume at `0x4c00`.
pub fn load_fpga_ciphertext() -> Option<([u32; 8], String)> {
    if let Ok(mut uci) = openwrt_uci::Uci::new() {
        for (section, option) in [
            ("optical", "fpga_ciphertext"),
            ("global", "fpga_ciphertext"),
        ] {
            if let Ok(Some(value)) = uci.get("fttr", section, option) {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    match parse_fpga_ciphertext(trimmed) {
                        Ok(words) => return Some((words, format!("uci:fttr.{section}.{option}"))),
                        Err(err) => {
                            eprintln!("[-] Ignoring invalid UCI fttr.{section}.{option}: {err}");
                        }
                    }
                }
            }
        }
    }

    for path in CIPHERTEXT_FILE_CANDIDATES {
        if let Ok(text) = std::fs::read_to_string(path) {
            match parse_fpga_ciphertext(&text) {
                Ok(words) => return Some((words, (*path).to_string())),
                Err(err) => {
                    eprintln!("[-] Ignoring invalid FPGA ciphertext file {path}: {err}");
                }
            }
        }
    }

    if let Some(found) = load_fpga_ciphertext_from_nvmem() {
        return Some(found);
    }

    load_fpga_ciphertext_from_factory_ubi()
}

// WTG backplane 2.5G HSGMII SerDes indirect configuration words.
const WTG_IND_SEQUENCE: [u32; 15] = [
    0x0750_0502,
    0x0532_86ff,
    0x0432_38ee,
    0x0433_01fd,
    0x053c_3fc0,
    0x053a_003f,
    0x074b_0190,
    0x074c_0190,
    0x0401_0c00,
    0x0401_0400,
    0x0401_0c00,
    0x0515_f968,
    0x050b_2020,
    0x0509_2584,
    0x0507_2e00,
];

// OLT GPON (mode 3: 2.488G DS / 1.244G US) PON SerDes bitfield sequence.
const PON_SERDES_BITS: [(u32, u8, u8, u32); 34] = [
    (0x00c0_c434, 5, 2, 1),
    (0x00c0_c404, 15, 12, 2),
    (0x00c0_c428, 3, 0, 0),
    (0x00c0_c438, 3, 2, 1),
    (0x00c0_c44c, 8, 8, 0),
    (0x00c0_c494, 2, 0, 7),
    (0x00c0_c514, 15, 15, 0),
    (0x00c0_c534, 5, 5, 1),
    (0x00c0_c484, 13, 13, 1),
    (0x00c0_c530, 13, 13, 0),
    (0x00c0_c558, 1, 0, 2),
    (0x00c0_c53c, 7, 0, 0x80),
    (0x00c0_c454, 0, 0, 0),
    (0x00c0_c4a4, 3, 3, 1),
    (0x00c0_c4a4, 10, 6, 1),
    (0x00c0_c4c8, 7, 0, 0xff),
    (0x00c0_c4c8, 9, 9, 0),
    (0x00c0_c4c8, 15, 15, 0),
    (0x00c0_c048, 3, 3, 1),
    (0x00c0_c048, 5, 5, 1),
    (0x00c0_c048, 7, 7, 1),
    (0x00c0_c4f0, 5, 0, 0),
    (0x00c0_c4f0, 12, 6, 0),
    (0x00c0_c4e8, 11, 6, 0),
    (0x00c0_c0a4, 15, 15, 0),
    (0x00c0_c03c, 9, 9, 1),
    (0x00c0_c48c, 2, 0, 0),
    (0x00c0_c098, 8, 8, 1),
    (0x00c0_c4f4, 6, 0, 0x7f),
    (0x00c0_c4c0, 2, 2, 0),
    (0x00c0_c4c0, 11, 11, 1),
    (0x00c0_c4c0, 14, 14, 1),
    (0x00c0_c540, 14, 14, 0),
    (0x00c0_c518, 13, 0, 0x432),
];

pub struct CaneOlt<B> {
    bus: B,
    generation: Option<FpgaGeneration>,
}

impl<B: CaneBus> CaneOlt<B> {
    pub fn new(bus: B) -> Self {
        Self {
            bus,
            generation: None,
        }
    }

    pub fn generation(&self) -> Option<FpgaGeneration> {
        self.generation
    }

    pub fn detect_generation(&mut self) -> io::Result<FpgaGeneration> {
        if let Some(generation) = self.generation {
            return Ok(generation);
        }
        if let Ok(chip_id) = self.bus.read_reg(REG_ASIC_CHIP_ID) {
            if is_umm1001m_chip_id(chip_id) {
                self.generation = Some(FpgaGeneration::Umm1001mAsic);
                return Ok(FpgaGeneration::Umm1001mAsic);
            }
        }
        let ver = self.read_version()?;
        let generation = if is_pango_gen1_version(ver) {
            FpgaGeneration::PangoGen1
        } else {
            FpgaGeneration::CaneGen2
        };
        self.generation = Some(generation);
        Ok(generation)
    }

    pub fn is_pango_gen1(&mut self) -> io::Result<bool> {
        Ok(self.detect_generation()? == FpgaGeneration::PangoGen1)
    }

    pub fn is_umm1001m_asic(&mut self) -> io::Result<bool> {
        Ok(self.detect_generation()? == FpgaGeneration::Umm1001mAsic)
    }

    pub fn bus(&self) -> &B {
        &self.bus
    }

    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    pub fn read_reg(&mut self, addr: u32) -> io::Result<u32> {
        self.bus.read_reg(addr)
    }

    pub fn write_reg(&mut self, addr: u32, val: u32) -> io::Result<()> {
        self.bus.write_reg(addr, val)
    }

    pub fn write_mask(&mut self, addr: u32, mask: u32, val: u32) -> io::Result<()> {
        let cur = self.bus.read_reg(addr)?;
        let next = (cur & !mask) | (val & mask);
        self.bus.write_reg(addr, next)
    }

    pub fn write_bits(&mut self, addr: u32, hi: u8, lo: u8, val: u32) -> io::Result<()> {
        debug_assert!(hi >= lo && hi < 32);
        let width = u32::from(hi - lo) + 1;
        let field_mask = if width == 32 {
            u32::MAX
        } else {
            (1u32 << width) - 1
        };
        self.write_mask(addr, field_mask << lo, (val & field_mask) << lo)
    }

    fn wtg_ind_write(&mut self, word: u32) -> io::Result<()> {
        self.bus.write_reg(0x00c0_9000, word)?;
        self.bus.write_reg(0x00c0_9004, 0x3)
    }

    pub fn read_version(&mut self) -> io::Result<u32> {
        self.bus.read_reg(REG_VERSION)
    }

    pub fn set_tx_enabled(&mut self, enabled: bool) -> io::Result<()> {
        // Cane FPGA register 0x20 is active-high TX_DISABLE (0 = ON, 1 = OFF).
        self.bus.write_reg(REG_TX_DISABLE, u32::from(!enabled))
    }

    pub fn is_tx_enabled(&mut self) -> io::Result<bool> {
        Ok((self.bus.read_reg(REG_TX_DISABLE)? & 1) == 0)
    }

    pub fn set_led_online(&mut self, any_o5: bool) -> io::Result<()> {
        let value = if self.is_pango_gen1()? {
            if any_o5 {
                PANGO_LED_ONLINE_O5
            } else {
                PANGO_LED_OFF
            }
        } else if any_o5 {
            LED_ONLINE_O5
        } else {
            LED_IDLE
        };
        self.bus.write_reg(REG_LED_CTRL, value)
    }

    /// FPGA authentication, pre-reset, and core mode setup using the default key.
    pub fn authenticate_and_pre_reset(&mut self) -> io::Result<AuthSummary> {
        self.authenticate_and_pre_reset_with_key(None, "default")
    }

    /// FPGA/ASIC authentication, pre-reset, and core mode setup with an explicit
    /// per-device 256-bit `HW_OLTFPGA_CIPHERTEXT` key (written to `0x57..=0x50`).
    pub fn authenticate_and_pre_reset_with_key(
        &mut self,
        ciphertext: Option<[u32; 8]>,
        ciphertext_source: &str,
    ) -> io::Result<AuthSummary> {
        if let Ok(chip_id) = self.bus.read_reg(REG_ASIC_CHIP_ID) {
            if is_umm1001m_chip_id(chip_id) {
                self.generation = Some(FpgaGeneration::Umm1001mAsic);

                // Exact stock V1.0.5 `onuinfo` (`chiptype == 3`) bringup:
                // disable laser -> GPIO 138 (`0x8a`) hard reset pulse (1ms low,
                // 500ms settle) -> keep laser off -> OLT_ASIC_IO_MUX -> soft reset
                // -> ETH_WorkMode=6 (2.5G HSGMII). No per-device FPGA ciphertext
                // authentication is required on the hardwired UMM1001M ASIC.
                self.set_tx_enabled(false)?;
                match self.bus.reset_pulse(1, 500) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::Unsupported => {}
                    Err(err) => return Err(err),
                }
                self.set_tx_enabled(false)?;

                self.bus.write_reg(0x00c0_0018, 0x0000_4e15)?;
                self.bus.write_reg(0x00c0_001c, 0)?;
                self.bus.write_reg(0x00c0_0020, 0)?;
                let _io_mux = self.bus.read_reg(0x00c0_0024)?;
                self.bus.write_reg(REG_ASIC_CHIP_ID, 0xa000_0000)?;

                self.bus.write_reg(REG_SOFT_RESET, 0)?;
                self.bus.sleep(Duration::from_millis(100));
                self.bus.write_reg(REG_SOFT_RESET, 1)?;
                self.bus.sleep(Duration::from_millis(50));
                self.bus.write_reg(REG_MODE, 6)?;

                let raw_ver = self.read_version().unwrap_or(0);
                let version = if is_valid_version(raw_ver) {
                    raw_ver
                } else {
                    ASIC_CHIP_ID_UMM1001M
                };
                let digest = [
                    self.bus.read_reg(0x58).unwrap_or(0),
                    self.bus.read_reg(0x59).unwrap_or(0),
                    self.bus.read_reg(0x5a).unwrap_or(0),
                    self.bus.read_reg(0x5b).unwrap_or(0),
                ];

                return Ok(AuthSummary {
                    version,
                    fpga_device: 3,
                    pango_gen1: false,
                    generation: FpgaGeneration::Umm1001mAsic,
                    status: 0,
                    digest,
                    ciphertext_source: "asic-bypass".to_string(),
                });
            }
        }

        let version = self.read_version()?;
        if !is_valid_version(version) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid Cane FPGA version 0x{version:08x}"),
            ));
        }

        let pango_gen1 = is_pango_gen1_version(version);
        let generation = if pango_gen1 {
            FpgaGeneration::PangoGen1
        } else {
            FpgaGeneration::CaneGen2
        };
        self.generation = Some(generation);
        let fpga_device = if pango_gen1 {
            self.bus.read_reg(REG_FPGA_DEVICE)?
        } else {
            0
        };
        let key_words = ciphertext.unwrap_or(DEFAULT_AUTH_KEY_WORDS);

        if pango_gen1 {
            // Keep laser disabled during bringup.
            self.set_tx_enabled(false)?;

            // Exact stock `sloader.sh` post-load GPON preamble/optical reset init
            // for Pango P2GL (`0x2309_1441`) / Xilinx A7 (`0x23xxxxxx`).
            // Preserves power-on GPON framing registers (`guard_time`, `Delimiter`,
            // `Max_distance`, `DiscoveryPeriod`, `PONcontrol`).
            self.bus.write_reg(REG_GPON_PREAM_PRER, 0x25)?;
            self.bus.write_reg(REG_GPON_PREAM_LEN, 0x22)?;
            self.bus.write_reg(REG_OPTICAL_RESET, 0x5)?;
            self.bus.write_reg(REG_PRBS_TESTMODE, 0x0010_0000)?;
            self.bus.write_reg(REG_SOFT_RESET, 1)?;

            for (idx, &word) in key_words.iter().enumerate() {
                self.bus.write_reg(0x57 - idx as u32, word)?;
            }
            self.bus.sleep(Duration::from_millis(1200));

            let status = self.bus.read_reg(0x5e)?;
            let digest = [
                self.bus.read_reg(0x58)?,
                self.bus.read_reg(0x59)?,
                self.bus.read_reg(0x5a)?,
                self.bus.read_reg(0x5b)?,
            ];

            return Ok(AuthSummary {
                version,
                fpga_device,
                pango_gen1: true,
                generation: FpgaGeneration::PangoGen1,
                status,
                digest,
                ciphertext_source: ciphertext_source.to_string(),
            });
        }

        if self.bus.read_reg(REG_MODE)? != 0 {
            self.bus.write_reg(REG_MODE, 0)?;
        }

        for (idx, &word) in key_words.iter().enumerate() {
            self.bus.write_reg(0x57 - idx as u32, word)?;
        }
        self.bus.sleep(Duration::from_millis(1200));

        let status = self.bus.read_reg(0x5e)?;
        let digest = [
            self.bus.read_reg(0x58)?,
            self.bus.read_reg(0x59)?,
            self.bus.read_reg(0x5a)?,
            self.bus.read_reg(0x5b)?,
        ];

        // NOTE: Do NOT pulse GPIO 138 (`PROG_B`) after loading the bitstream;
        // asserting `PROG_B` clears the Cane FPGA configuration SRAM. Soft reset
        // below via `REG_SOFT_RESET` (0x10) resets the OLT logic cleanly while
        // preserving the loaded bitstream.

        // Keep laser disabled during SerDes and MAC bringup.
        self.set_tx_enabled(false)?;
        self.bus.write_reg(0x00c0_0018, 0x0000_4e15)?;
        self.bus.write_reg(0x00c0_001c, 0)?;
        self.bus.write_reg(0x00c0_0020, 0)?;
        self.bus.write_reg(0x00c0_0044, 0xa000_0000)?;

        self.bus.write_reg(REG_SOFT_RESET, 0)?;
        self.bus.sleep(Duration::from_millis(100));
        self.bus.write_reg(REG_SOFT_RESET, 1)?;
        self.bus.sleep(Duration::from_millis(50));
        self.bus.write_reg(REG_MODE, 6)?;

        Ok(AuthSummary {
            version,
            fpga_device,
            pango_gen1: false,
            generation: FpgaGeneration::CaneGen2,
            status,
            digest,
            ciphertext_source: ciphertext_source.to_string(),
        })
    }

    /// Initializes the Cane FPGA WTG 2.5G HSGMII backplane SerDes (facing SoC Port 6).
    ///
    /// On Gen1 Pango P2GL bitstreams (`0x23xxxxxx`), HSGMII SerDes is managed
    /// inside the FPGA bitstream and the `0x00c0_xxxx` APB window does not exist,
    /// so this returns `Ok(true)` immediately.
    pub fn init_wtg_serdes(&mut self) -> io::Result<bool> {
        if self.is_pango_gen1()? {
            return Ok(true);
        }
        self.write_bits(0x00c0_80f8, 3, 3, 0)?;
        self.write_bits(0x00c0_80f8, 1, 1, 0)?;

        let mut ready = false;
        let deadline = Instant::now() + Duration::from_millis(100);
        for _ in 0..2000 {
            if (self.bus.read_reg(0x00c0_8008)? & (1 << 6)) != 0 {
                ready = true;
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            self.bus.sleep(Duration::from_micros(50));
        }

        self.write_bits(0x00c0_8028, 9, 8, 1)?;
        self.write_bits(0x00c0_8028, 21, 20, 1)?;
        self.wtg_ind_write(0x0002_70d0)?;
        self.write_bits(0x00c0_8028, 14, 14, 1)?;
        self.write_bits(0x00c0_8028, 13, 13, 1)?;
        self.write_bits(0x00c0_8028, 12, 12, 1)?;
        self.write_bits(0x00c0_8028, 10, 10, 1)?;
        self.write_bits(0x00c0_8010, 19, 15, 0)?;
        self.write_bits(0x00c0_8010, 4, 0, 0x12)?;

        for &word in &WTG_IND_SEQUENCE {
            self.wtg_ind_write(word)?;
        }

        self.write_bits(0x00c0_80f8, 3, 3, 1)?;
        self.write_bits(0x00c0_80f8, 1, 1, 1)?;
        Ok(ready)
    }

    fn poll_pon_serdes_bit(&mut self, bit: u32, max_ms: u32) -> io::Result<bool> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(max_ms));
        for _ in 0..max_ms.max(1) {
            if (self.bus.read_reg(0x00c0_c5c0)? & bit) != 0 {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                break;
            }
            self.bus.sleep(Duration::from_millis(1));
        }
        Ok(false)
    }

    /// Initializes the Cane FPGA GPON 2.488G/1.244G PON SerDes (mode 3).
    ///
    /// On Gen1 Pango P2GL bitstreams (`0x23xxxxxx`), PON SerDes is configured
    /// directly inside the bitstream (`0x00c0_xxxx` is unmapped), so this returns
    /// `Ok((0, true))` immediately.
    pub fn init_olt_pon_serdes(&mut self) -> io::Result<(u32, bool)> {
        if self.is_pango_gen1()? {
            return Ok((0, true));
        }
        self.write_bits(0x00c0_80f8, 2, 2, 0)?;
        self.write_bits(0x00c0_80f8, 0, 0, 0)?;
        self.write_bits(0x00c0_8004, 1, 1, 1)?;
        let cckrdy = self.poll_pon_serdes_bit(1 << 25, 101)?;
        let follow_ms = if cckrdy { 501 } else { 30 };

        self.write_bits(0x00c0_8004, 2, 2, 1)?;
        self.write_bits(0x00c0_0018, 0, 0, 1)?;

        for &(addr, hi, lo, val) in &PON_SERDES_BITS {
            self.write_bits(addr, hi, lo, val)?;
        }

        self.write_bits(0x00c0_8004, 0, 0, 1)?;
        let clkrdy = self.poll_pon_serdes_bit(1 << 24, if cckrdy { 101 } else { 30 })?;
        let offset_k = self.poll_pon_serdes_bit(1 << 23, follow_ms)?;
        let bernotify = self.poll_pon_serdes_bit(1 << 22, follow_ms)?;

        self.bus.write_reg(0x00c0_cc10, 0)?;
        self.bus.write_reg(0x00c0_ca28, 0)?;
        self.write_bits(0x00c0_cc1c, 0, 0, 1)?;
        self.bus.write_reg(0x00c0_cc18, 0xc)?;
        self.bus.write_reg(0x00c0_cc18, 0)?;
        self.bus.write_reg(0x00c0_cc14, 0x6)?;
        self.bus.write_reg(0x00c0_cc14, 0)?;

        self.write_bits(0x00c0_80f8, 2, 2, 1)?;
        self.write_bits(0x00c0_80f8, 0, 0, 1)?;
        let status = self.bus.read_reg(0x00c0_c5c0)?;
        Ok((status, cckrdy && clkrdy && offset_k && bernotify))
    }

    /// Enables the Cane FPGA / UMM1001M ASIC Ethernet/XGMAC bridge, OMCI Mode 0x13
    /// framer, and GPON MAC tables. Leaves laser TX in the requested state.
    pub fn init_gpon_mac_and_omci(&mut self, tx_enabled: bool) -> io::Result<()> {
        let generation = self.detect_generation()?;
        if generation == FpgaGeneration::PangoGen1 {
            // Pulse active-low `REG_SOFT_RESET` (0x10: 0 -> 1) AFTER `fttr0`
            // HSGMII link is up to flush any stale frames from Pango P2GL's
            // internal ETH0/PON/OMCI FIFOs while preserving bitstream, auth,
            // and GPON framing registers.
            self.bus.write_reg(REG_SOFT_RESET, 0)?;
            self.bus.sleep(Duration::from_millis(50));
            self.bus.write_reg(REG_SOFT_RESET, 1)?;
            self.bus.sleep(Duration::from_millis(50));

            // Configure OMCI framer MACs + EtherType 0x8888 so upstream OMCI
            // frames arrive on native `fttr0` matching `omci.rs` while leaving
            // `Vlan_act` (0x30005) at its Pango default (0x3).
            self.bus.write_reg(REG_OMCI_OLT_MAC_LO, 0xd35a_1310)?;
            self.bus.write_reg(REG_OMCI_OLT_MAC_HI, 0x0000_5408)?;
            self.bus.write_reg(REG_OMCI_ONU_MAC_LO, 0x1111_1111)?;
            self.bus.write_reg(REG_OMCI_ONU_MAC_HI, 0x0000_0011)?;
            self.bus.write_reg(REG_OMCI_ETHERTYPE, 0x0000_8888)?;

            // Restore Pango GPON MAC framing defaults if a previous boot wiped them.
            if self.bus.read_reg(REG_GPON_DELIMITER)? == 0 {
                self.bus.write_reg(REG_GPON_GUARD_TIME, 0x0000_4040)?;
                self.bus.write_reg(REG_GPON_PREAM_PRER, 0x25)?;
                self.bus.write_reg(REG_GPON_PREAM_LEN, 0x22)?;
                self.bus.write_reg(REG_GPON_DELIMITER, 0x00ab_5983)?;
                self.bus.write_reg(REG_GPON_MAX_DIST, 0x0000_1f40)?;
                self.bus.write_reg(REG_GPON_DISC_PERIOD, 0x2)?;
                self.bus.write_reg(REG_GPON_CTRL, 0x3)?;
            }

            // Exact stock `drv_gpon_fpga_glb_reg_init` (libponrelay.so):
            // RSSI_td_tw = 0xc0c8 and upstream PLOAM bit 3 enabled.
            self.bus.write_reg(REG_RSSI_TD_TW, 0x0000_c0c8)?;
            self.write_mask(REG_UPLOAM_MASK, 1 << 3, 1 << 3)?;

            self.set_led_online(false)?;
            return self.set_tx_enabled(tx_enabled);
        }

        let is_asic = generation == FpgaGeneration::Umm1001mAsic;

        self.bus.write_reg(REG_XGMAC_CTRL, 0x0000_0107)?;
        self.bus.write_reg(REG_SOFT_RESET, 1)?;

        // Configure OMCI Mode 0x13 (64-byte EtherType 0x8888 frames).
        self.bus.write_reg(REG_OMCI_MODE, 0)?;
        self.bus.write_reg(REG_OMCI_OLT_MAC_LO, 0xd35a_1310)?;
        self.bus.write_reg(REG_OMCI_OLT_MAC_HI, 0x0000_5408)?;
        self.bus.write_reg(REG_OMCI_ONU_MAC_LO, 0x1111_1111)?;
        self.bus.write_reg(REG_OMCI_ONU_MAC_HI, 0x0000_0011)?;
        self.bus.write_reg(REG_OMCI_ETHERTYPE, 0x0000_8888)?;
        self.bus.write_reg(REG_OMCI_MODE, 0x13)?;

        // Configure GPON MAC core registers.
        // On UMM1001M ASIC, 0x40024 bit0 is `test_dbru_en` (keep 0 for normal DBA);
        // on Cane Gen2 FPGA it is the DBA write-unlock latch (1).
        self.bus
            .write_reg(REG_GPON_DBA_UNLOCK, u32::from(!is_asic))?;
        self.bus.write_reg(0x0004_000c, 0xff)?;
        self.bus.write_reg(0x0004_0029, 0xc140)?;
        self.bus.write_reg(0x0004_0001, 0x30)?;
        self.bus.write_reg(0x0004_0002, 0x22)?;
        self.write_mask(0x0004_0022, 0x0000_000f, 0)?;
        self.bus.write_reg(0x0004_0011, 0x0250)?;
        self.write_mask(0x0004_001f, 0x0000_ffff, 0x00fa)?;
        self.bus.write_reg(REG_MODE, 6)?;
        self.bus.write_reg(REG_GPON_CTRL, 4)?;

        if is_asic {
            // Exact stock `UMM1001M_regInit()` (libasicdrv.so) SRAM & table clears.
            for addr in 0x0004_0400..=0x0004_047f {
                self.bus.write_reg(addr, 0)?;
            }
            for addr in 0x0004_0800..=0x0004_08ff {
                self.bus.write_reg(addr, 0)?;
            }
            for addr in 0x0004_1000..=0x0004_10ff {
                self.bus.write_reg(addr, 0)?;
            }
            for addr in 0x0004_1800..=0x0004_18ff {
                let _ = self.bus.read_reg(addr)?;
            }
            for addr in 0x0004_2000..=0x0004_23ff {
                self.bus.write_reg(addr, 0)?;
            }
            for addr in 0x0004_3000..=0x0004_3ffe {
                self.bus.write_reg(addr, 0)?;
            }
        } else {
            // Zero-clear indirect GPON SRAM tables on Cane Gen2 FPGA.
            for addr in 0x0004_0400..=0x0004_040f {
                self.bus.write_reg(addr, 0)?;
            }
            for addr in 0x0004_0800..=0x0004_080f {
                self.bus.write_reg(addr, 0)?;
            }
            for addr in 0x0004_1000..=0x0004_101f {
                self.bus.write_reg(addr, 0)?;
            }
        }

        // UMM1001M receives no OMCI replies with the Gen2 downstream
        // format bit set. Keep the 0x13 framing selected above on ASIC.
        if !is_asic {
            self.bus.write_reg(REG_OMCI_MODE, 0x1b)?;
        }

        // Flush clear-on-read counter banks.
        for range in [
            0x0002_0480..=0x0002_0482,
            0x0002_0880..=0x0002_0882,
            0x0003_0040..=0x0003_0045,
            0x0003_0080..=0x0003_0093,
            0x0003_00c0..=0x0003_00ca,
            0x0003_00d0..=0x0003_00da,
            0x0003_1100..=0x0003_110f,
            0x0003_2100..=0x0003_210f,
            0x0004_0042..=0x0004_0043,
            0x0004_0080..=0x0004_008d,
            0x0004_0300..=0x0004_033f,
        ] {
            for addr in range {
                let _ = self.bus.read_reg(addr)?;
            }
        }

        if is_asic {
            // W1C any pending GPON MAC interrupts (exact `UMM1001M_regInit` tail).
            let pending = self.bus.read_reg(REG_GPON_INTR_STS)?;
            if pending != 0 {
                self.bus.write_reg(REG_GPON_INTR_CLR, pending)?;
            }
        } else {
            // Sync frame/seed counter on Cane Gen2 FPGA.
            let seed = self.bus.read_reg(REG_SEED_SRC)?;
            self.bus
                .write_reg(REG_SEED_CTRL, if seed != 0 { seed } else { 1 })?;
        }

        self.set_led_online(false)?;
        self.set_tx_enabled(tx_enabled)
    }

    pub fn hw_slot(&mut self, logical_slot: u8) -> io::Result<u8> {
        if logical_slot >= MAX_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cane FPGA ONU slot must be 0..15",
            ));
        }
        Ok(hw_slot_for(self.detect_generation()?, logical_slot))
    }

    fn pango_send_raw_ploam(&mut self, w0: u32, w1: u32, w2: u32) -> io::Result<()> {
        self.wait_ploam_tx_ready()?;
        self.bus.write_reg(REG_PLOAM_TX_CTRL, 0)?;
        self.bus.write_reg(REG_PLOAM_TX_W0, w0)?;
        self.bus.write_reg(REG_PLOAM_TX_W1, w1)?;
        self.bus.write_reg(REG_PLOAM_TX_W2, w2)?;
        self.bus.write_reg(REG_PLOAM_TX_CTRL, 1)?;
        self.wait_ploam_tx_ready()?;
        self.bus.write_reg(REG_PLOAM_TX_CTRL, 0)
    }

    /// Exact stock `libponrelay.so` (`0x52550` + `fpga_onu_state_polling` hold-bit
    /// clear) deactivation for a Pango P2GL hardware ONU slot: hold DBA, wait 10ms,
    /// clear `ONU_Status`, send `Deactivate_ONU-ID (0x05)` via `0x40007..0x4000a`,
    /// then release the hold bit so the ONU can immediately re-range to O5.
    fn pango_deactivate_hw_slot(&mut self, hw_slot: u8) -> io::Result<()> {
        let fix_bw_reg = REG_PANGO_DBA_BASE + u32::from(hw_slot) * 2 + 1;
        let st_reg = REG_SLOT_STATE_BASE + u32::from(hw_slot) * 4 + 3;
        self.bus.write_reg(fix_bw_reg, PANGO_DBA_HOLD_BIT)?;
        self.bus.sleep(Duration::from_millis(10));
        self.bus.write_reg(st_reg, 0)?;
        let deactivate_w0 = (u32::from(hw_slot) << 24) | 0x0005_0000;
        let _ = self.pango_send_raw_ploam(deactivate_w0, 0, 0);
        self.bus.write_reg(fix_bw_reg, 0)
    }

    pub fn poll_slot(&mut self, slot: u8) -> io::Result<SlotObservation> {
        self.poll_slot_with_cache(slot, None, true)
    }

    /// Polls one ONU slot, optionally reusing cached `(raw_status, vendor, serial, eqd)`
    /// for already-online slots whose status register is unchanged and skipping
    /// `ONU_DBA_FixBW` reads on offline Pango Gen1 slots when `check_stale_hold` is false.
    pub fn poll_slot_with_cache(
        &mut self,
        slot: u8,
        cached: Option<(u32, [u8; 4], [u8; 4], u32)>,
        check_stale_hold: bool,
    ) -> io::Result<SlotObservation> {
        let generation = self.detect_generation()?;
        let pango_gen1 = generation == FpgaGeneration::PangoGen1;
        let hw_slot = self.hw_slot(slot)?;
        let base = REG_SLOT_STATE_BASE + u32::from(hw_slot) * 4;
        let raw_status = self.bus.read_reg(base + 3)?;
        let (online_o5, pango_fix_bw) = match generation {
            FpgaGeneration::PangoGen1 => {
                // Match stock `fpga_onu_state_polling`: when bits[31:30]==0 and any of
                // bits[23:20] are latched (e.g. ONU dropped with status=0x00bf0000),
                // clear bits[23:20] and transmit `Deactivate_ONU-ID` so the ONU exits
                // its stale O5 state and immediately re-ranges.
                if (raw_status >> 30) == 0 && (raw_status & 0x00f0_0000) != 0 {
                    self.bus.write_reg(base + 3, raw_status & 0xff0f_ffff)?;
                    self.pango_deactivate_hw_slot(hw_slot)?;
                    return Ok(SlotObservation {
                        slot,
                        online_o5: false,
                        raw_status,
                        vendor: [0; 4],
                        serial: [0; 4],
                        eqd: 0,
                    });
                }
                // Stock `ONU_Status` (`0x40803 + 4*hw_slot`) + `ONU_DBA_FixBW`
                // (`0x40401 + 2*hw_slot`): bits[31:30] != 0 (active), bits[21:18] != 0 (O5),
                // and `PANGO_DBA_ACTIVE_BIT` (bit 18, `0x40000`) confirms OMCC is ready.
                let status_o5 = (raw_status >> 30) != 0 && (raw_status & 0x003c_0000) != 0;
                if !status_o5 && !check_stale_hold {
                    (false, 0)
                } else {
                    let fix_bw_reg = REG_PANGO_DBA_BASE + u32::from(hw_slot) * 2 + 1;
                    let fix_bw = self.bus.read_reg(fix_bw_reg)?;
                    let ready = status_o5 && (fix_bw & PANGO_DBA_ACTIVE_BIT) != 0;
                    (ready, fix_bw)
                }
            }
            FpgaGeneration::Umm1001mAsic => {
                // Exact stock `libasicdrv.so` `drv_get_onu_us_state`:
                // bits[31:30] != 0 (active) and bit 19 set => O5 online
                // (bit 18 = O4, bit 17 = O3, bits[31:30] == 0 = O1).
                let o5 = (raw_status >> 30) != 0 && (raw_status & (1 << 19)) != 0;
                (o5, 0)
            }
            FpgaGeneration::CaneGen2 => ((raw_status & 0x3) == 3, 0),
        };
        if !online_o5 {
            if pango_gen1 && (pango_fix_bw & PANGO_DBA_HOLD_BIT) != 0 {
                // Match stock `fpga_onu_state_polling`: clear any stale DBA hold bit
                // on offline slots so newly ranging ONUs are never frozen.
                let fix_bw_reg = REG_PANGO_DBA_BASE + u32::from(hw_slot) * 2 + 1;
                self.bus
                    .write_reg(fix_bw_reg, pango_fix_bw & !PANGO_DBA_HOLD_BIT)?;
            }
            return Ok(SlotObservation {
                slot,
                online_o5: false,
                raw_status,
                vendor: [0; 4],
                serial: [0; 4],
                eqd: 0,
            });
        }
        if let Some((cached_status, vendor, serial, eqd)) = cached {
            if cached_status == raw_status {
                return Ok(SlotObservation {
                    slot,
                    online_o5: true,
                    raw_status,
                    vendor,
                    serial,
                    eqd,
                });
            }
        }
        let sn_lo = self.bus.read_reg(base)?;
        let sn_hi = self.bus.read_reg(base + 1)?;
        let eqd = self.bus.read_reg(base + 2)?;
        Ok(SlotObservation {
            slot,
            online_o5: true,
            raw_status,
            vendor: sn_hi.to_be_bytes(),
            serial: sn_lo.to_be_bytes(),
            eqd,
        })
    }

    /// Exact stock `libasicdrv.so` `drv_set_onu_tcont_dba_profile` atomic guard
    /// update for one UMM1001M ASIC `(hw_slot, tcont)` entry:
    /// write guard `0x0001_4bf0` (`RA=1, RM=0x4bf0`) to `ONU_DBA_RA_RM`, write
    /// `RF` to `ONU_DBA_RF`, then commit `(RA << 16) | RM` to `ONU_DBA_RA_RM`.
    fn write_asic_tcont_dba(
        &mut self,
        hw_slot: u8,
        tcont: u8,
        rf: u16,
        ra: u16,
        rm: u16,
    ) -> io::Result<()> {
        let addr0 = REG_SLOT_DBA_BASE + (u32::from(hw_slot) << 5) + (u32::from(tcont) << 2);
        self.bus.write_reg(addr0, 0x0001_4bf0)?;
        self.bus.write_reg(addr0 + 1, u32::from(rf))?;
        self.bus
            .write_reg(addr0, (u32::from(ra) << 16) | u32::from(rm))
    }

    /// Programs the Cane FPGA / UMM1001M ASIC per-slot OMCC + business DBA grants.
    pub fn activate_slot_dba(&mut self, slot: u8) -> io::Result<()> {
        let generation = self.detect_generation()?;
        let hw_slot = self.hw_slot(slot)?;
        match generation {
            FpgaGeneration::PangoGen1 => {
                // Pango P2GL hardware DBA grants bandwidth automatically on O5;
                // software clears the per-ONU hold bit (bit 16) in `ONU_DBA_FixBW`.
                let fix_bw_reg = REG_PANGO_DBA_BASE + u32::from(hw_slot) * 2 + 1;
                let cur = self.bus.read_reg(fix_bw_reg)?;
                if (cur & PANGO_DBA_HOLD_BIT) != 0 {
                    self.bus.write_reg(fix_bw_reg, cur & !PANGO_DBA_HOLD_BIT)?;
                }
                Ok(())
            }
            FpgaGeneration::Umm1001mAsic => {
                self.write_asic_tcont_dba(hw_slot, 0, 0, 0x003c, 0x003c)?;
                self.write_asic_tcont_dba(hw_slot, 1, 0, 0x0000, 0x4bf0)
            }
            FpgaGeneration::CaneGen2 => {
                let base = REG_SLOT_DBA_BASE + (u32::from(hw_slot) << 5);
                self.bus.write_reg(REG_GPON_DBA_UNLOCK, 0)?;
                self.bus.write_reg(base, 0x003c_003c)?;
                self.bus.write_reg(base + 1, 0)?;
                self.bus.write_reg(base + 2, 0)?;
                self.bus.write_reg(base + 4, 0x0000_4bf0)?;
                self.bus.write_reg(base + 5, 0)?;
                self.bus.write_reg(base + 6, 0)?;
                self.bus.write_reg(REG_GPON_CTRL, 5)
            }
        }
    }

    /// Revokes per-slot business DBA grants (retaining or clearing management).
    pub fn revoke_slot_business_dba(&mut self, slot: u8) -> io::Result<()> {
        let generation = self.detect_generation()?;
        let hw_slot = self.hw_slot(slot)?;
        match generation {
            FpgaGeneration::PangoGen1 => {
                // On Pango P2GL, `ONU_DBA_FixBW` bit 16 (`PANGO_DBA_HOLD_BIT`) freezes
                // ALL DBA grants including OMCC, causing the ONU to drop out of O5.
                // Business traffic is already gated by the per-slot VLAN netdev admin
                // state (`fttr{slot+1}` DOWN), so leave hardware DBA active here.
                Ok(())
            }
            FpgaGeneration::Umm1001mAsic => self.write_asic_tcont_dba(hw_slot, 1, 0, 0, 0),
            FpgaGeneration::CaneGen2 => {
                let base = REG_SLOT_DBA_BASE + (u32::from(hw_slot) << 5);
                self.bus.write_reg(REG_GPON_DBA_UNLOCK, 0)?;
                self.bus.write_reg(base + 4, 0)?;
                self.bus.write_reg(base + 5, 0)?;
                self.bus.write_reg(base + 6, 0)?;
                self.bus.write_reg(REG_GPON_CTRL, 5)
            }
        }
    }

    /// Clears all DBA grant entries for a retired/offline slot.
    pub fn deactivate_slot_dba(&mut self, slot: u8) -> io::Result<()> {
        let generation = self.detect_generation()?;
        let hw_slot = self.hw_slot(slot)?;
        match generation {
            FpgaGeneration::PangoGen1 => self.pango_deactivate_hw_slot(hw_slot),
            FpgaGeneration::Umm1001mAsic => {
                self.write_asic_tcont_dba(hw_slot, 0, 0, 0, 0)?;
                self.write_asic_tcont_dba(hw_slot, 1, 0, 0, 0)
            }
            FpgaGeneration::CaneGen2 => {
                let base = REG_SLOT_DBA_BASE + (u32::from(hw_slot) << 5);
                self.bus.write_reg(REG_GPON_DBA_UNLOCK, 0)?;
                for off in [0u32, 1, 2, 4, 5, 6] {
                    self.bus.write_reg(base + off, 0)?;
                }
                self.bus.write_reg(REG_GPON_CTRL, 5)
            }
        }
    }

    /// Transmits a 12-byte downstream PLOAM message (FPGA appends CRC-8).
    pub fn send_ploam(&mut self, frame: &PloamFrame) -> io::Result<()> {
        let mut bytes = frame.to_bytes();
        if self.is_pango_gen1()? {
            // Pango P2GL hardware MAC automatically transmits standard G.984.3
            // Assign_Alloc-ID (`0x0e`) and Configure_Port-ID (`0x0a`) during
            // hardware ranging (`0x4008a`/`0x4008b`); stock `libponrelay.so`
            // never injects `0x0e` via `0x40007..0x4000a`. Moreover,
            // `PloamFrame::assign_alloc_id` uses the H3C/Cane byte layout
            // (`[type, alloc_hi, alloc_lo]`), which confuses standard GPON ONUs
            // if sent raw through Pango's G.984.3 PLOAM transmitter.
            if bytes[1] == 0x0e {
                return Ok(());
            }
            if frame.onu_id < MAX_SLOTS {
                bytes[0] = hw_slot_for(FpgaGeneration::PangoGen1, frame.onu_id);
            }
            let w0 = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let w1 = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            let w2 = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
            return self.pango_send_raw_ploam(w0, w1, w2);
        }
        let w0 = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let w1 = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let w2 = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);

        self.wait_ploam_tx_ready()?;
        self.bus.write_reg(REG_PLOAM_TX_W0, w0)?;
        self.bus.write_reg(REG_PLOAM_TX_W1, w1)?;
        self.bus.write_reg(REG_PLOAM_TX_W2, w2)?;
        self.bus.write_reg(REG_PLOAM_TX_CTRL, 0)?;
        self.bus.write_reg(REG_PLOAM_TX_CTRL, 1)?;
        self.wait_ploam_tx_ready()?;
        self.bus.write_reg(REG_PLOAM_TX_CTRL, 0)
    }

    fn wait_ploam_tx_ready(&mut self) -> io::Result<()> {
        for _ in 0..300 {
            if (self.bus.read_reg(REG_PLOAM_TX_CTRL)? & 0x2) == 0 {
                return Ok(());
            }
            self.bus.sleep(Duration::from_micros(50));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Cane FPGA PLOAM TX busy timeout",
        ))
    }

    /// Reads per-slot DS/US GEM diagnostic registers (`0x31100+hw`, `0x32100+hw`).
    pub fn read_slot_gem_diag(&mut self, slot: u8) -> io::Result<(u32, u32)> {
        let hw_slot = self.hw_slot(slot)?;
        let ds = self.bus.read_reg(REG_DS_GEM_BASE + u32::from(hw_slot))?;
        let us = self.bus.read_reg(REG_US_GEM_BASE + u32::from(hw_slot))?;
        Ok((ds, us))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    pub(crate) struct MockCaneBus {
        pub regs: BTreeMap<u32, u32>,
        pub reads: Vec<u32>,
        pub writes: Vec<(u32, u32)>,
        pub resets: Vec<(u32, u32)>,
    }

    impl MockCaneBus {
        pub(crate) fn new_ready() -> Self {
            let mut bus = Self::default();
            bus.regs.insert(REG_VERSION, EXPECTED_VERSION);
            bus.regs.insert(0x00c0_8008, 1 << 6);
            bus.regs
                .insert(0x00c0_c5c0, (1 << 25) | (1 << 24) | (1 << 23) | (1 << 22));
            bus.regs.insert(REG_SEED_SRC, 0x1234);
            bus
        }
    }

    impl CaneBus for MockCaneBus {
        fn read_reg(&mut self, addr: u32) -> io::Result<u32> {
            self.reads.push(addr);
            Ok(*self.regs.get(&addr).unwrap_or(&0))
        }

        fn write_reg(&mut self, addr: u32, val: u32) -> io::Result<()> {
            self.regs.insert(addr, val);
            self.writes.push((addr, val));
            Ok(())
        }

        fn reset_pulse(&mut self, low_ms: u32, settle_ms: u32) -> io::Result<()> {
            self.resets.push((low_ms, settle_ms));
            Ok(())
        }

        fn sleep(&mut self, _duration: Duration) {}
    }

    #[test]
    fn uapi_struct_layouts_match_c_contract() {
        assert_eq!(std::mem::size_of::<CaneFpgaReg>(), 8);
        assert_eq!(std::mem::size_of::<CaneFpgaStatus>(), 16);
        assert_eq!(std::mem::size_of::<CaneFpgaResetPulse>(), 16);
        assert_eq!(std::mem::size_of::<CaneFpgaLoadBegin>(), 16);
        assert_eq!(std::mem::size_of::<CaneFpgaLoadEnd>(), 16);
        assert_eq!(std::mem::size_of::<CaneFpgaCalibration>(), 1040);
    }

    #[test]
    fn full_init_sequence_writes_expected_registers_and_keeps_laser_off() {
        let mut olt = CaneOlt::new(MockCaneBus::new_ready());
        olt.authenticate_and_pre_reset().unwrap();
        assert!(olt.bus().resets.is_empty());
        assert_eq!(olt.read_reg(REG_TX_DISABLE).unwrap(), 1);
        assert_eq!(olt.read_reg(REG_MODE).unwrap(), 6);

        assert!(olt.init_wtg_serdes().unwrap());
        assert_eq!(olt.read_reg(0x00c0_9000).unwrap(), 0x0507_2e00);

        let (pon_sts, pon_locked) = olt.init_olt_pon_serdes().unwrap();
        assert!(pon_locked);
        assert_ne!(pon_sts, 0);
        olt.init_gpon_mac_and_omci(false).unwrap();
        assert_eq!(olt.read_reg(REG_XGMAC_CTRL).unwrap(), 0x0107);
        assert_eq!(olt.read_reg(REG_OMCI_ETHERTYPE).unwrap(), 0x8888);
        assert_eq!(olt.read_reg(REG_OMCI_MODE).unwrap(), 0x1b);
        assert_eq!(olt.read_reg(REG_SEED_CTRL).unwrap(), 0x1234);
        assert_eq!(olt.read_reg(REG_LED_CTRL).unwrap(), LED_IDLE);
        assert!(!olt.is_tx_enabled().unwrap());

        olt.set_tx_enabled(true).unwrap();
        assert!(olt.is_tx_enabled().unwrap());
        assert_eq!(olt.read_reg(REG_TX_DISABLE).unwrap(), 0);
    }

    #[test]
    fn serdes_init_completes_non_fatally_when_apb_window_is_unmapped() {
        let mut bus = MockCaneBus::default();
        bus.regs.insert(REG_VERSION, EXPECTED_VERSION);
        let mut olt = CaneOlt::new(bus);

        let auth = olt.authenticate_and_pre_reset().unwrap();
        assert_eq!(auth.version, EXPECTED_VERSION);
        assert!(!auth.pango_gen1);
        assert!(!olt.init_wtg_serdes().unwrap());
        let (pon_sts, pon_locked) = olt.init_olt_pon_serdes().unwrap();
        assert!(!pon_locked);
        assert_eq!(pon_sts, 0);
    }

    #[test]
    fn pango_gen1_init_preserves_gpon_framing_and_decodes_o5_status() {
        let mut bus = MockCaneBus::default();
        bus.regs.insert(REG_VERSION, 0x2309_1441);
        bus.regs.insert(REG_FPGA_DEVICE, 1);
        bus.regs.insert(REG_GPON_GUARD_TIME, 0x4040);
        bus.regs.insert(REG_GPON_DELIMITER, 0x00ab_5983);
        bus.regs.insert(REG_GPON_MAX_DIST, 0x1f40);
        bus.regs.insert(REG_GPON_DISC_PERIOD, 2);
        bus.regs.insert(REG_GPON_CTRL, 3);
        bus.regs.insert(REG_OMCI_MODE, 3);
        let mut olt = CaneOlt::new(bus);

        let key = [
            0x1111_2222,
            0x3333_4444,
            0x5555_6666,
            0x7777_8888,
            0x9999_aaaa,
            0xbbbb_cccc,
            0xdddd_eeee,
            0xffff_0001,
        ];
        let auth = olt
            .authenticate_and_pre_reset_with_key(Some(key), "test")
            .unwrap();
        assert!(auth.pango_gen1);
        assert_eq!(auth.fpga_device, 1);
        assert_eq!(olt.read_reg(0x57).unwrap(), 0x1111_2222);
        assert_eq!(olt.read_reg(0x50).unwrap(), 0xffff_0001);
        assert_eq!(olt.read_reg(REG_GPON_PREAM_PRER).unwrap(), 0x25);
        assert_eq!(olt.read_reg(REG_GPON_PREAM_LEN).unwrap(), 0x22);
        assert_eq!(olt.read_reg(REG_OPTICAL_RESET).unwrap(), 0x5);
        assert_eq!(olt.read_reg(REG_PRBS_TESTMODE).unwrap(), 0x0010_0000);
        assert!(olt.init_wtg_serdes().unwrap());
        assert_eq!(olt.init_olt_pon_serdes().unwrap(), (0, true));

        olt.init_gpon_mac_and_omci(false).unwrap();
        assert_eq!(olt.read_reg(REG_GPON_DELIMITER).unwrap(), 0x00ab_5983);
        assert_eq!(olt.read_reg(REG_GPON_CTRL).unwrap(), 3);
        assert_eq!(olt.read_reg(REG_OMCI_MODE).unwrap(), 3);
        assert_eq!(olt.read_reg(REG_OMCI_ETHERTYPE).unwrap(), 0x8888);
        assert_eq!(olt.read_reg(REG_RSSI_TD_TW).unwrap(), 0xc0c8);
        assert_eq!(olt.read_reg(REG_UPLOAM_MASK).unwrap(), 1 << 3);
        // Never touches Gen2-only 0x00c0_xxxx APB window or XGMAC.
        assert!(!olt
            .bus()
            .writes
            .iter()
            .any(|&(a, _)| (a & 0x00ff_0000) == 0x00c0_0000));

        // Simulate Huawei ONU online O5 in Pango P2GL hardware slot 63 (logical slot 0).
        // 0x40800 + 63 * 4 = 0x408fc..0x408ff; DBA FixBW = 0x40401 + 63 * 2 = 0x4047f.
        olt.bus_mut().regs.insert(0x408fc, 0x1234_5678);
        olt.bus_mut().regs.insert(0x408fd, 0x4857_5443); // "HWTC"
        olt.bus_mut().regs.insert(0x408fe, 0x0000_0953);
        olt.bus_mut().regs.insert(0x408ff, 0xc03f_0000); // active + O5
                                                         // Until OMCC ready bit (bit 18 = 0x40000) is set, slot is not yet online.
        olt.bus_mut().regs.insert(0x4047f, 0);
        assert!(!olt.poll_slot(0).unwrap().online_o5);

        olt.bus_mut().regs.insert(0x4047f, 0x001e_0000); // OMCC active (bit 18)
        let obs = olt.poll_slot(0).unwrap();
        assert_eq!(obs.slot, 0);
        assert!(obs.online_o5);
        assert_eq!(&obs.vendor, b"HWTC");
        assert_eq!(obs.serial, [0x12, 0x34, 0x56, 0x78]);
        assert_eq!(obs.eqd, 0x0953);

        // Revoking business DBA on Pango Gen1 must NOT freeze OMCC via bit 16.
        olt.revoke_slot_business_dba(0).unwrap();
        assert_eq!(olt.read_reg(0x4047f).unwrap(), 0x001e_0000);

        // Activate clears any stale hold bit.
        olt.bus_mut().regs.insert(0x4047f, 0x001f_0000);
        olt.activate_slot_dba(0).unwrap();
        assert_eq!(olt.read_reg(0x4047f).unwrap() & PANGO_DBA_HOLD_BIT, 0);

        // Pango Gen1 skips non-G.984.3 Assign_Alloc-ID (0x0e) PLOAM injection because
        // hardware MAC auto-transmits Assign_Alloc-ID during ranging.
        olt.bus_mut().regs.insert(REG_PLOAM_TX_W0, 0);
        olt.send_ploam(&PloamFrame::assign_alloc_id(0)).unwrap();
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W0).unwrap(), 0);

        // Deactivate pulses hold bit, clears ONU_Status, sends Deactivate_ONU-ID (0x05)
        // to hw_slot 63 (0x3f), and releases hold bit so the ONU can re-range.
        olt.deactivate_slot_dba(0).unwrap();
        assert_eq!(olt.read_reg(0x408ff).unwrap(), 0);
        assert_eq!(olt.read_reg(0x4047f).unwrap() & PANGO_DBA_HOLD_BIT, 0);
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W0).unwrap(), 0x3f05_0000);
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W1).unwrap(), 0);

        // Stale drop (bits[31:30]==0, bits[23:20]!=0, e.g. 0x00bf0000) triggers automatic
        // cleanup and Deactivate_ONU-ID transmission so the ONU immediately re-ranges.
        olt.bus_mut().regs.insert(REG_PLOAM_TX_W0, 0);
        olt.bus_mut().regs.insert(0x408ff, 0x00bf_0000);
        let dropped = olt.poll_slot(0).unwrap();
        assert!(!dropped.online_o5);
        assert_eq!(olt.read_reg(0x408ff).unwrap(), 0);
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W0).unwrap(), 0x3f05_0000);

        // Offline poll clears any lingering hold bit so re-ranging is never blocked.
        olt.bus_mut().regs.insert(0x4047f, PANGO_DBA_HOLD_BIT);
        let offline = olt.poll_slot(0).unwrap();
        assert!(!offline.online_o5);
        assert_eq!(olt.read_reg(0x4047f).unwrap() & PANGO_DBA_HOLD_BIT, 0);

        // Other PLOAM messages (e.g. Deactivate_ONU-ID) translate logical slot 0 -> 0x3f.
        olt.bus_mut().regs.insert(REG_PLOAM_TX_W0, 0);
        olt.send_ploam(&PloamFrame::new(0, 0x05, [0; 10])).unwrap();
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W0).unwrap(), 0x3f05_0000);
    }

    #[test]
    fn parse_fpga_ciphertext_handles_stock_and_compact_formats() {
        let stock = "HW_OLTFPGA_CIPHERTEXT=01020304,05060708,090a0b0c,0d0e0f10,11121314,15161718,191a1b1c,1d1e1f20";
        let words = parse_fpga_ciphertext(stock).unwrap();
        assert_eq!(words[0], 0x0102_0304);
        assert_eq!(words[7], 0x1d1e_1f20);

        let compact = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
        assert_eq!(parse_fpga_ciphertext(compact).unwrap(), words);

        assert!(parse_fpga_ciphertext("deadbeef").is_err());
    }

    #[test]
    fn parse_fpga_ciphertext_factory_bytes_handles_erased_and_nul_padded() {
        let erased = [0xffu8; FACTORY_FPGA_CIPHERTEXT_CAPACITY];
        assert!(parse_fpga_ciphertext_factory_bytes(&erased).is_none());

        let zeroed = [0x00u8; FACTORY_FPGA_CIPHERTEXT_CAPACITY];
        assert!(parse_fpga_ciphertext_factory_bytes(&zeroed).is_none());

        let key = "01020304,05060708,090a0b0c,0d0e0f10,11121314,15161718,191a1b1c,1d1e1f20";
        let mut slot = [0xffu8; FACTORY_FPGA_CIPHERTEXT_CAPACITY];
        slot[..key.len()].copy_from_slice(key.as_bytes());
        slot[key.len()] = 0x00;
        let words = parse_fpga_ciphertext_factory_bytes(&slot).unwrap().unwrap();
        assert_eq!(words[0], 0x0102_0304);
        assert_eq!(words[7], 0x1d1e_1f20);

        let mut invalid = [0xffu8; FACTORY_FPGA_CIPHERTEXT_CAPACITY];
        invalid[..8].copy_from_slice(b"deadbeef");
        invalid[8] = 0x00;
        assert!(parse_fpga_ciphertext_factory_bytes(&invalid)
            .unwrap()
            .is_err());
    }

    #[test]
    fn slot_poll_and_dba_activation_follow_hardware_offsets() {
        let mut bus = MockCaneBus::new_ready();
        // Slot 3 -> 0x4080c..0x4080f
        bus.regs.insert(0x4080c, 0x0102_0304);
        bus.regs.insert(0x4080d, 0x5254_4b47); // "RTKG"
        bus.regs.insert(0x4080e, 0x0000_1234);
        bus.regs.insert(0x4080f, 0x0000_0003); // O5

        let mut olt = CaneOlt::new(bus);
        let obs = olt.poll_slot(3).unwrap();
        assert!(obs.online_o5);
        assert_eq!(&obs.vendor, b"RTKG");
        assert_eq!(obs.serial, [0x01, 0x02, 0x03, 0x04]);
        assert_eq!(obs.eqd, 0x1234);

        olt.activate_slot_dba(3).unwrap();
        assert_eq!(olt.read_reg(0x41060).unwrap(), 0x003c_003c);
        assert_eq!(olt.read_reg(0x41064).unwrap(), 0x0000_4bf0);
        assert_eq!(olt.read_reg(REG_GPON_CTRL).unwrap(), 5);

        olt.revoke_slot_business_dba(3).unwrap();
        assert_eq!(olt.read_reg(0x41060).unwrap(), 0x003c_003c);
        assert_eq!(olt.read_reg(0x41064).unwrap(), 0);
    }

    #[test]
    fn ploam_tx_packs_three_big_endian_words() {
        let mut olt = CaneOlt::new(MockCaneBus::new_ready());
        let frame = PloamFrame::new(2, 0x0a, [0x10, 0x90, 0x01, 0, 0, 0, 0, 0, 0, 0]);
        olt.send_ploam(&frame).unwrap();
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W0).unwrap(), 0x020a_1090);
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W1).unwrap(), 0x0100_0000);
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W2).unwrap(), 0x0000_0000);
    }

    #[test]
    fn set_led_online_uses_generation_specific_register_encoding() {
        let mut cane = CaneOlt::new(MockCaneBus::new_ready());
        cane.set_led_online(false).unwrap();
        assert_eq!(cane.read_reg(REG_LED_CTRL).unwrap(), LED_IDLE);
        cane.set_led_online(true).unwrap();
        assert_eq!(cane.read_reg(REG_LED_CTRL).unwrap(), LED_ONLINE_O5);

        let mut pango_bus = MockCaneBus::default();
        pango_bus.regs.insert(REG_VERSION, 0x2309_1441);
        let mut pango = CaneOlt::new(pango_bus);
        pango.set_led_online(false).unwrap();
        assert_eq!(pango.read_reg(REG_LED_CTRL).unwrap(), PANGO_LED_OFF);
        pango.set_led_online(true).unwrap();
        assert_eq!(pango.read_reg(REG_LED_CTRL).unwrap(), PANGO_LED_ONLINE_O5);
    }

    #[test]
    fn poll_slot_with_cache_skips_redundant_sram_reads() {
        let mut pango_bus = MockCaneBus::default();
        pango_bus.regs.insert(REG_VERSION, 0x2309_1441);
        // Logical slot 0 -> hw_slot 63: base=0x408fc, status=0x408ff, fix_bw=0x4047f.
        let mut pango = CaneOlt::new(pango_bus);
        assert_eq!(
            pango.detect_generation().unwrap(),
            FpgaGeneration::PangoGen1
        );

        // Offline slot with check_stale_hold=false reads only status (1 reg, not 2).
        pango.bus_mut().reads.clear();
        let obs = pango.poll_slot_with_cache(0, None, false).unwrap();
        assert!(!obs.online_o5);
        assert_eq!(pango.bus().reads, vec![0x408ff]);

        // Offline slot with check_stale_hold=true clears stale hold bit.
        pango.bus_mut().regs.insert(0x4047f, PANGO_DBA_HOLD_BIT);
        pango.bus_mut().reads.clear();
        pango.bus_mut().writes.clear();
        let obs = pango.poll_slot_with_cache(0, None, true).unwrap();
        assert!(!obs.online_o5);
        assert_eq!(pango.bus().reads, vec![0x408ff, 0x4047f]);
        assert_eq!(pango.bus().writes, vec![(0x4047f, 0)]);

        // Online slot with unchanged cached raw_status reuses SN/EqD without reading base..base+2.
        let o5_status = 0x4004_0000;
        pango.bus_mut().regs.insert(0x408fc, 0x1122_3344);
        pango.bus_mut().regs.insert(0x408fd, 0x4857_5443); // "HWTC"
        pango.bus_mut().regs.insert(0x408fe, 0x0000_5678);
        pango.bus_mut().regs.insert(0x408ff, o5_status);
        pango.bus_mut().regs.insert(0x4047f, PANGO_DBA_ACTIVE_BIT);
        pango.bus_mut().reads.clear();
        let cached = (o5_status, *b"HWTC", [0x11, 0x22, 0x33, 0x44], 0x5678);
        let obs = pango.poll_slot_with_cache(0, Some(cached), false).unwrap();
        assert!(obs.online_o5);
        assert_eq!(&obs.vendor, b"HWTC");
        assert_eq!(obs.serial, [0x11, 0x22, 0x33, 0x44]);
        assert_eq!(obs.eqd, 0x5678);
        assert_eq!(pango.bus().reads, vec![0x408ff, 0x4047f]);

        // If raw_status changes, cache misses and SN/EqD are re-read.
        pango.bus_mut().regs.insert(0x408ff, 0xc004_0000);
        pango.bus_mut().reads.clear();
        let obs = pango.poll_slot_with_cache(0, Some(cached), false).unwrap();
        assert!(obs.online_o5);
        assert_eq!(
            pango.bus().reads,
            vec![0x408ff, 0x4047f, 0x408fc, 0x408fd, 0x408fe]
        );
    }

    #[test]
    fn umm1001m_asic_detects_initializes_decodes_o5_and_programs_atomic_dba() {
        let mut bus = MockCaneBus::default();
        bus.regs.insert(REG_ASIC_CHIP_ID, 0x0000_9690);
        bus.regs.insert(0x00c0_8008, 1 << 6);
        bus.regs
            .insert(0x00c0_c5c0, (1 << 25) | (1 << 24) | (1 << 23) | (1 << 22));
        bus.regs.insert(REG_GPON_INTR_STS, 0x0000_0025);
        let mut olt = CaneOlt::new(bus);

        assert_eq!(
            olt.detect_generation().unwrap(),
            FpgaGeneration::Umm1001mAsic
        );

        let auth = olt.authenticate_and_pre_reset().unwrap();
        assert_eq!(auth.generation, FpgaGeneration::Umm1001mAsic);
        assert_eq!(auth.version, ASIC_CHIP_ID_UMM1001M);
        assert_eq!(auth.fpga_device, 3);
        assert_eq!(auth.status, 0);
        assert_eq!(auth.ciphertext_source, "asic-bypass");
        // Hard reset pulse on GPIO 138 (1ms low, 500ms settle) + IO MUX + soft reset.
        assert_eq!(olt.bus().resets, vec![(1, 500)]);
        assert_eq!(olt.read_reg(0x00c0_0018).unwrap(), 0x0000_4e15);
        assert_eq!(olt.read_reg(REG_ASIC_CHIP_ID).unwrap(), 0xa000_0000);
        assert_eq!(olt.read_reg(REG_MODE).unwrap(), 6);
        // Never touches FPGA ciphertext auth regs 0x50..0x57 on ASIC.
        assert!(!olt
            .bus()
            .writes
            .iter()
            .any(|&(a, _)| (0x50..=0x57).contains(&a)));

        assert!(olt.init_wtg_serdes().unwrap());
        let (_sts, locked) = olt.init_olt_pon_serdes().unwrap();
        assert!(locked);

        olt.init_gpon_mac_and_omci(false).unwrap();
        assert_eq!(olt.read_reg(REG_GPON_DBA_UNLOCK).unwrap(), 0);
        assert_eq!(olt.read_reg(REG_OMCI_MODE).unwrap(), 0x13);
        assert_eq!(olt.read_reg(REG_GPON_INTR_CLR).unwrap(), 0x0000_0025);
        assert_eq!(olt.read_reg(REG_LED_CTRL).unwrap(), LED_IDLE);
        assert!(!olt.is_tx_enabled().unwrap());

        // UMM1001M O5 decode: bits[31:30]!=0 && bit19 set (O4=bit18, O3=bit17, O1=bits[31:30]==0).
        // Slot 2 -> hw_slot 2 -> 0x40808..0x4080b.
        olt.bus_mut().regs.insert(0x40808, 0xdead_beef);
        olt.bus_mut().regs.insert(0x40809, 0x4857_5443); // "HWTC"
        olt.bus_mut().regs.insert(0x4080a, 0x0000_0777);
        for non_o5 in [0x0008_0000u32, 0x4004_0000, 0x4002_0000, 0x0000_0003] {
            olt.bus_mut().regs.insert(0x4080b, non_o5);
            assert!(!olt.poll_slot(2).unwrap().online_o5);
        }
        olt.bus_mut().regs.insert(0x4080b, 0x4008_0000); // active + bit19 (O5)
        let obs = olt.poll_slot(2).unwrap();
        assert!(obs.online_o5);
        assert_eq!(&obs.vendor, b"HWTC");
        assert_eq!(obs.serial, [0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(obs.eqd, 0x0777);

        // Atomic guard DBA write for slot 2 (base = 0x41040, TCONT0=+0/+1, TCONT1=+4/+5).
        olt.bus_mut().writes.clear();
        olt.activate_slot_dba(2).unwrap();
        assert_eq!(
            olt.bus().writes,
            vec![
                (0x41040, 0x0001_4bf0),
                (0x41041, 0),
                (0x41040, 0x003c_003c),
                (0x41044, 0x0001_4bf0),
                (0x41045, 0),
                (0x41044, 0x0000_4bf0),
            ]
        );

        olt.bus_mut().writes.clear();
        olt.revoke_slot_business_dba(2).unwrap();
        assert_eq!(
            olt.bus().writes,
            vec![(0x41044, 0x0001_4bf0), (0x41045, 0), (0x41044, 0)]
        );

        olt.bus_mut().writes.clear();
        olt.send_ploam(&PloamFrame::gpon_assign_alloc_id(0, 257, true))
            .unwrap();
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W0).unwrap(), 0x000a_1010);
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W1).unwrap(), 0x0100_0000);
        assert_eq!(olt.read_reg(REG_PLOAM_TX_W2).unwrap(), 0x0000_0000);
    }
}
