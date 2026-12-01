//! Cane 2.5G GPON FTTR FPGA ioctl client and hardware register sequences.
//!
//! Talks strictly to `/dev/fpga_mdio` provided by the open-source
//! `tyfza1-cane-fpga` kernel module (no `/dev/mem`, no sysfs GPIO).
use crate::pon_engine::ploam::PloamFrame;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::io::AsRawFd,
    path::Path,
    thread,
    time::Duration,
};

pub const DEVICE_PATH: &str = "/dev/fpga_mdio";
pub const EXPECTED_VERSION: u32 = 0x2402_2300;
pub const MAX_SLOTS: u8 = 16;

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

pub const LOAD_FORCE: u32 = 1 << 0;
pub const CAL_MAX_BYTES: usize = 1024;

// Core FPGA register map.
pub const REG_VERSION: u32 = 0x0000_0000;
pub const REG_SOFT_RESET: u32 = 0x0000_0010;
pub const REG_MODE: u32 = 0x0000_0011;
pub const REG_TX_DISABLE: u32 = 0x0000_0020;
pub const REG_LED_CTRL: u32 = 0x0000_0080;
pub const REG_XGMAC_CTRL: u32 = 0x0001_0001;

pub const LED_IDLE: u32 = 0x0024_9249;
pub const LED_ONLINE_O5: u32 = 0x0020_9249;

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
pub const REG_GPON_CTRL: u32 = 0x0004_0006;
pub const REG_PLOAM_TX_CTRL: u32 = 0x0004_0007;
pub const REG_PLOAM_TX_W0: u32 = 0x0004_0008;
pub const REG_PLOAM_TX_W1: u32 = 0x0004_0009;
pub const REG_PLOAM_TX_W2: u32 = 0x0004_000a;
pub const REG_GPON_DBA_UNLOCK: u32 = 0x0004_0024;
pub const REG_SEED_CTRL: u32 = 0x0004_0060;
pub const REG_SEED_SRC: u32 = 0x0004_0068;
pub const REG_PLOAM_RX_PTR: u32 = 0x0004_00f0;
pub const REG_SLOT_STATE_BASE: u32 = 0x0004_0800;
pub const REG_PLOAM_RX_FIFO_BASE: u32 = 0x0004_0c00;
pub const REG_SLOT_DBA_BASE: u32 = 0x0004_1000;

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

        let mut buf = [0u8; 4096];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            self.file.write_all(&buf[..n])?;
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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AuthSummary {
    pub status: u32,
    pub digest: [u32; 4],
}

// Cane FPGA hardware authentication key (registers 0x57 down to 0x50).
const AUTH_KEY_REGS: [(u32, u32); 8] = [
    (0x57, 0xb3d7_f618),
    (0x56, 0x739c_a63b),
    (0x55, 0x0d50_153b),
    (0x54, 0x69a8_9c0e),
    (0x53, 0xb2e0_c2e2),
    (0x52, 0xd313_dae3),
    (0x51, 0x7bfa_9f2f),
    (0x50, 0x6d32_14e6),
];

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
}

impl<B: CaneBus> CaneOlt<B> {
    pub fn new(bus: B) -> Self {
        Self { bus }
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
        self.bus
            .write_reg(REG_LED_CTRL, if any_o5 { LED_ONLINE_O5 } else { LED_IDLE })
    }

    /// FPGA authentication, GPIO PROG_B/ASIC reset pulse, pre-reset, and core mode setup.
    pub fn authenticate_and_pre_reset(&mut self) -> io::Result<AuthSummary> {
        let version = self.read_version()?;
        if version != EXPECTED_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unexpected Cane FPGA version 0x{version:08x} (expected 0x{EXPECTED_VERSION:08x})"
                ),
            ));
        }
        if self.bus.read_reg(REG_MODE)? != 0 {
            self.bus.write_reg(REG_MODE, 0)?;
        }

        for &(addr, word) in &AUTH_KEY_REGS {
            self.bus.write_reg(addr, word)?;
        }
        self.bus.sleep(Duration::from_millis(1200));

        let status = self.bus.read_reg(0x5e)?;
        let digest = [
            self.bus.read_reg(0x58)?,
            self.bus.read_reg(0x59)?,
            self.bus.read_reg(0x5a)?,
            self.bus.read_reg(0x5b)?,
        ];

        // Post-auth ASIC reset pulse on GPIO 138 (10 ms low, 500 ms settle).
        self.bus.reset_pulse(10, 500)?;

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

        Ok(AuthSummary { status, digest })
    }

    /// Initializes the Cane FPGA WTG 2.5G HSGMII backplane SerDes (facing SoC Port 6).
    pub fn init_wtg_serdes(&mut self) -> io::Result<()> {
        self.write_bits(0x00c0_80f8, 3, 3, 0)?;
        self.write_bits(0x00c0_80f8, 1, 1, 0)?;

        let mut ready = false;
        for _ in 0..2000 {
            if (self.bus.read_reg(0x00c0_8008)? & (1 << 6)) != 0 {
                ready = true;
                break;
            }
            self.bus.sleep(Duration::from_micros(1));
        }
        if !ready {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Cane FPGA WTG SerDes ready bit timed out",
            ));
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
        Ok(())
    }

    fn poll_pon_serdes_bit(&mut self, bit: u32, max_ms: u32, label: &str) -> io::Result<()> {
        for _ in 0..max_ms {
            if (self.bus.read_reg(0x00c0_c5c0)? & bit) != 0 {
                return Ok(());
            }
            self.bus.sleep(Duration::from_millis(1));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("Cane FPGA OLT PON SerDes {label} timed out"),
        ))
    }

    /// Initializes the Cane FPGA GPON 2.488G/1.244G PON SerDes (mode 3).
    pub fn init_olt_pon_serdes(&mut self) -> io::Result<u32> {
        self.write_bits(0x00c0_80f8, 2, 2, 0)?;
        self.write_bits(0x00c0_80f8, 0, 0, 0)?;
        self.write_bits(0x00c0_8004, 1, 1, 1)?;
        self.poll_pon_serdes_bit(1 << 25, 101, "cckrdy_ring")?;

        self.write_bits(0x00c0_8004, 2, 2, 1)?;
        self.write_bits(0x00c0_0018, 0, 0, 1)?;

        for &(addr, hi, lo, val) in &PON_SERDES_BITS {
            self.write_bits(addr, hi, lo, val)?;
        }

        self.write_bits(0x00c0_8004, 0, 0, 1)?;
        self.poll_pon_serdes_bit(1 << 24, 101, "polling_clkrdy")?;
        self.poll_pon_serdes_bit(1 << 23, 501, "offset_k")?;
        self.poll_pon_serdes_bit(1 << 22, 501, "bernotify")?;

        self.bus.write_reg(0x00c0_cc10, 0)?;
        self.bus.write_reg(0x00c0_ca28, 0)?;
        self.write_bits(0x00c0_cc1c, 0, 0, 1)?;
        self.bus.write_reg(0x00c0_cc18, 0xc)?;
        self.bus.write_reg(0x00c0_cc18, 0)?;
        self.bus.write_reg(0x00c0_cc14, 0x6)?;
        self.bus.write_reg(0x00c0_cc14, 0)?;

        self.write_bits(0x00c0_80f8, 2, 2, 1)?;
        self.write_bits(0x00c0_80f8, 0, 0, 1)?;
        self.bus.read_reg(0x00c0_c5c0)
    }

    /// Enables the Cane FPGA Ethernet/XGMAC bridge, OMCI Mode 0x13 framer, and
    /// GPON MAC tables. Leaves laser TX in the requested state.
    pub fn init_gpon_mac_and_omci(&mut self, tx_enabled: bool) -> io::Result<()> {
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
        self.bus.write_reg(REG_GPON_DBA_UNLOCK, 1)?;
        self.bus.write_reg(0x0004_000c, 0xff)?;
        self.bus.write_reg(0x0004_0029, 0xc140)?;
        self.bus.write_reg(0x0004_0001, 0x30)?;
        self.bus.write_reg(0x0004_0002, 0x22)?;
        self.write_mask(0x0004_0022, 0x0000_000f, 0)?;
        self.bus.write_reg(0x0004_0011, 0x0250)?;
        self.write_mask(0x0004_001f, 0x0000_ffff, 0x00fa)?;
        self.bus.write_reg(REG_MODE, 6)?;
        self.bus.write_reg(REG_GPON_CTRL, 4)?;

        // Zero-clear indirect GPON SRAM tables.
        for addr in 0x0004_0400..=0x0004_040f {
            self.bus.write_reg(addr, 0)?;
        }
        for addr in 0x0004_0800..=0x0004_080f {
            self.bus.write_reg(addr, 0)?;
        }
        for addr in 0x0004_1000..=0x0004_101f {
            self.bus.write_reg(addr, 0)?;
        }

        // Flush clear-on-read counter banks.
        for range in [
            0x0002_0480..=0x0002_0482,
            0x0002_0880..=0x0002_0882,
            0x0003_0040..=0x0003_0045,
            0x0003_0080..=0x0003_0093,
            0x0003_00c0..=0x0003_00ca,
            0x0003_00d0..=0x0003_00da,
            0x0004_0042..=0x0004_0043,
            0x0004_0080..=0x0004_008d,
            0x0004_0300..=0x0004_033f,
        ] {
            for addr in range {
                let _ = self.bus.read_reg(addr)?;
            }
        }

        // Sync frame/seed counter.
        let seed = self.bus.read_reg(REG_SEED_SRC)?;
        self.bus
            .write_reg(REG_SEED_CTRL, if seed != 0 { seed } else { 1 })?;

        self.set_led_online(false)?;
        self.set_tx_enabled(tx_enabled)
    }

    pub fn poll_slot(&mut self, slot: u8) -> io::Result<SlotObservation> {
        if slot >= MAX_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cane FPGA ONU slot must be 0..15",
            ));
        }
        let base = REG_SLOT_STATE_BASE + u32::from(slot) * 4;
        let raw_status = self.bus.read_reg(base + 3)?;
        let online_o5 = (raw_status & 0x3) == 3;
        if !online_o5 {
            return Ok(SlotObservation {
                slot,
                online_o5: false,
                raw_status,
                vendor: [0; 4],
                serial: [0; 4],
                eqd: 0,
            });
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

    /// Programs the Cane FPGA per-slot OMCC + business DBA bandwidth grants.
    pub fn activate_slot_dba(&mut self, slot: u8) -> io::Result<()> {
        if slot >= MAX_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cane FPGA ONU slot must be 0..15",
            ));
        }
        let base = REG_SLOT_DBA_BASE + (u32::from(slot) << 5);
        self.bus.write_reg(REG_GPON_DBA_UNLOCK, 0)?;
        self.bus.write_reg(base, 0x003c_003c)?;
        self.bus.write_reg(base + 1, 0)?;
        self.bus.write_reg(base + 2, 0)?;
        self.bus.write_reg(base + 4, 0x0000_4bf0)?;
        self.bus.write_reg(base + 5, 0)?;
        self.bus.write_reg(base + 6, 0)?;
        self.bus.write_reg(REG_GPON_CTRL, 5)
    }

    /// Revokes per-slot business DBA grants (retaining or clearing management).
    pub fn revoke_slot_business_dba(&mut self, slot: u8) -> io::Result<()> {
        if slot >= MAX_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cane FPGA ONU slot must be 0..15",
            ));
        }
        let base = REG_SLOT_DBA_BASE + (u32::from(slot) << 5);
        self.bus.write_reg(REG_GPON_DBA_UNLOCK, 0)?;
        self.bus.write_reg(base + 4, 0)?;
        self.bus.write_reg(base + 5, 0)?;
        self.bus.write_reg(base + 6, 0)?;
        self.bus.write_reg(REG_GPON_CTRL, 5)
    }

    /// Clears all DBA grant entries for a retired/offline slot.
    pub fn deactivate_slot_dba(&mut self, slot: u8) -> io::Result<()> {
        if slot >= MAX_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cane FPGA ONU slot must be 0..15",
            ));
        }
        let base = REG_SLOT_DBA_BASE + (u32::from(slot) << 5);
        self.bus.write_reg(REG_GPON_DBA_UNLOCK, 0)?;
        for off in [0u32, 1, 2, 4, 5, 6] {
            self.bus.write_reg(base + off, 0)?;
        }
        self.bus.write_reg(REG_GPON_CTRL, 5)
    }

    /// Transmits a 12-byte downstream PLOAM message (FPGA appends CRC-8).
    pub fn send_ploam(&mut self, frame: &PloamFrame) -> io::Result<()> {
        let bytes = frame.to_bytes();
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

    /// Reads per-slot DS/US GEM diagnostic registers (`0x31100+s`, `0x32100+s`).
    pub fn read_slot_gem_diag(&mut self, slot: u8) -> io::Result<(u32, u32)> {
        if slot >= MAX_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cane FPGA ONU slot must be 0..15",
            ));
        }
        let ds = self.bus.read_reg(REG_DS_GEM_BASE + u32::from(slot))?;
        let us = self.bus.read_reg(REG_US_GEM_BASE + u32::from(slot))?;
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
        assert_eq!(olt.bus().resets, vec![(10, 500)]);
        assert_eq!(olt.read_reg(REG_TX_DISABLE).unwrap(), 1);
        assert_eq!(olt.read_reg(REG_MODE).unwrap(), 6);

        olt.init_wtg_serdes().unwrap();
        assert_eq!(olt.read_reg(0x00c0_9000).unwrap(), 0x0507_2e00);

        olt.init_olt_pon_serdes().unwrap();
        olt.init_gpon_mac_and_omci(false).unwrap();
        assert_eq!(olt.read_reg(REG_XGMAC_CTRL).unwrap(), 0x0107);
        assert_eq!(olt.read_reg(REG_OMCI_ETHERTYPE).unwrap(), 0x8888);
        assert_eq!(olt.read_reg(REG_OMCI_MODE).unwrap(), 0x13);
        assert_eq!(olt.read_reg(REG_SEED_CTRL).unwrap(), 0x1234);
        assert_eq!(olt.read_reg(REG_LED_CTRL).unwrap(), LED_IDLE);
        assert!(!olt.is_tx_enabled().unwrap());

        olt.set_tx_enabled(true).unwrap();
        assert!(olt.is_tx_enabled().unwrap());
        assert_eq!(olt.read_reg(REG_TX_DISABLE).unwrap(), 0);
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
}
