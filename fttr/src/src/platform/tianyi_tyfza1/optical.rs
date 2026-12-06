//! Downlink OLT BOSA (`UX3326S`, `GN25L99`, `TSO40201`) transceiver control
//! via the FPGA internal I2C master (`0x70..0x7d`), factory calibration
//! (`bosa_olt_calibration` / `rtkoltbosa_k.bin`), and calibrated DDMI telemetry.
use super::fpga::{CaneBus, CaneDevice, CaneOlt};
use fttr_api::{
    MeasurementEvidence, NativeCalibrationApplication, NativeCalibrationInfo,
    NativeCalibrationTable, PlatformCalibrationProfile,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REG_I2C_BUS: u32 = 0x70;
const REG_I2C_ERR: u32 = 0x78;
const REG_I2C_CMD: u32 = 0x79;
const REG_I2C_DEV: u32 = 0x7a;
const REG_I2C_OFF: u32 = 0x7b;
const REG_I2C_RX: u32 = 0x7c;
const REG_I2C_TX: u32 = 0x7d;

const I2C_CMD_START: u32 = 1 << 0;
const I2C_CMD_DATA_2BYTE: u32 = 1 << 1;

const GN25L99_REG_TX_CTRL: u8 = 0x04;
const GN25L99_REG_TX_STATUS: u8 = 0x17;
const GN25L99_TX_CTRL_DIS_PIN_OVERRIDE: u8 = 1 << 0;
const GN25L99_TX_CTRL_SW_DISABLE_MASK: u8 = (1 << 1) | (1 << 2);
const GN25L99_TX_STATUS_FAULT_PIN: u8 = 1 << 0;
const GN25L99_TX_STATUS_DIS_PIN: u8 = 1 << 1;
const GN25L99_TX_STATUS_SHUTDOWN: u8 = 1 << 2;
const GN25L99_TX_STATUS_LOW_MASK: u8 =
    GN25L99_TX_STATUS_FAULT_PIN | GN25L99_TX_STATUS_DIS_PIN | GN25L99_TX_STATUS_SHUTDOWN;

const UX3326S_ADDR_WRITE: u32 = 0xd0;
const UX3326S_ADDR_READ: u32 = 0xd1;

pub const CHIP_TYPE_UX3326: u8 = 0x01;
pub const CHIP_TYPE_GN25L99: u8 = 0x0a;
pub const CHIP_TYPE_TSO40201: u8 = 0x14;

pub const CAL_UX3326_BLOB_BYTES: usize = 0x24c;
pub const CAL_TSO40201_BLOB_BYTES: usize = 0x274;
pub const CAL_GN25L99_BLOB_BYTES: usize = 0x295;
pub const CAL_MIN_BLOB_BYTES: usize = CAL_UX3326_BLOB_BYTES;
pub const CAL_REG_OFFSET: usize = 0x1c;
pub const CAL_REG_COUNT: usize = 56;
pub const GN25L99_REG_COUNT: usize = 128;
pub const TSO40201_REG_COUNT: usize = 96;
const CAL_CHECKSUM_INDEX: usize = 2;
const CAL_CHIP_TYPE_INDEX: usize = 3;
const CAL_I2C_ADDR_INDEX: usize = 4;
const CAL_DDM_HEADER_OFFSET: usize = 0x08;
const CAL_DDM_HEADER_BYTES: usize = 20;
const DDM_SAMPLE_MAX_AGE: Duration = Duration::from_secs(30);

const CAL_FILE_CANDIDATES: &[&str] = &[
    "/etc/rtkoltbosa_k.bin",
    "/usr/lib/fttr/rtkoltbosa_k.bin",
    "/var/config/rtkoltbosa_k.bin",
    "/tmp/rtkoltbosa_k.bin",
];

// Verified 56-byte UX3326S fallback calibration table (regs 0x00..=0x37).
pub const UX3326S_DEFAULT_CAL: [u8; CAL_REG_COUNT] = [
    0x0d, 0x5a, 0x52, 0x00, 0x00, 0x3c, 0xff, 0x05, 0x9b, 0x53, 0x61, 0x45, 0x3b, 0x00, 0x00, 0x00,
    0x00, 0xa3, 0xf8, 0xb0, 0xb0, 0x0c, 0x0c, 0x18, 0x3b, 0x40, 0x66, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x24, 0x01, 0x02, 0x99, 0x03, 0x72, 0x40, 0x20,
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Ux3326sRawDdm {
    pub bias_raw: u16,
    pub temp_raw: u16,
    pub tx_power_raw: u16,
    pub vcc_raw: u16,
}

/// Per-channel DDMI calibration coefficients stored in the `bosa_olt_calibration`
/// / `rtkoltbosa_k.bin` header (`blob[0x08..0x1c]`), shared by `UX3326S`,
/// `GN25L99`, and `TSO40201` in stock `rtkoltbosa`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DdmCalibration {
    pub tx_slope: u16,
    pub tx_offset: i16,
    pub rx_slope: u16,
    pub rx_offset: i16,
    pub temp_slope: u16,
    pub temp_offset: i16,
    pub bias_slope: u16,
    pub bias_offset: i16,
    pub vcc_slope: u16,
    pub vcc_offset: i16,
}

impl DdmCalibration {
    pub fn from_blob_header(raw: &[u8]) -> Option<Self> {
        if raw.len() < CAL_DDM_HEADER_OFFSET + CAL_DDM_HEADER_BYTES {
            return None;
        }
        let u16_be = |off: usize| u16::from_be_bytes([raw[off], raw[off + 1]]);
        let i16_be = |off: usize| i16::from_be_bytes([raw[off], raw[off + 1]]);
        Some(Self {
            tx_slope: u16_be(0x08),
            tx_offset: i16_be(0x0a),
            rx_slope: u16_be(0x0c),
            rx_offset: i16_be(0x0e),
            temp_slope: u16_be(0x10),
            temp_offset: i16_be(0x12),
            bias_slope: u16_be(0x14),
            bias_offset: i16_be(0x16),
            vcc_slope: u16_be(0x18),
            vcc_offset: i16_be(0x1a),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibratedDdm {
    pub temperature_celsius: Option<f32>,
    pub vcc_voltage: Option<f32>,
    pub laser_bias_current_ma: Option<f32>,
    pub tx_power_dbm: Option<f32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DdmRegisters {
    temp: u8,
    vcc: u8,
    bias: u8,
    tx_power: u8,
    select_page_zero: bool,
}

fn ddm_registers_for_chip_type(chip_type: u8) -> DdmRegisters {
    match chip_type {
        CHIP_TYPE_GN25L99 => DdmRegisters {
            temp: 0x66,
            vcc: 0x70,
            bias: 0x6a,
            tx_power: 0x6c,
            select_page_zero: false,
        },
        CHIP_TYPE_TSO40201 => DdmRegisters {
            temp: 0x26,
            vcc: 0x32,
            bias: 0x2a,
            tx_power: 0x2c,
            select_page_zero: false,
        },
        _ => DdmRegisters {
            temp: 0x2e,
            vcc: 0x30,
            bias: 0x32,
            tx_power: 0x34,
            select_page_zero: true,
        },
    }
}

pub fn chip_name_for_type(chip_type: u8) -> &'static str {
    match chip_type {
        CHIP_TYPE_GN25L99 => "GN25L99",
        CHIP_TYPE_TSO40201 => "TSO40201",
        _ => "UX3326S",
    }
}

#[derive(Clone, Debug)]
pub struct CalibrationBlob {
    pub source: String,
    pub raw: Vec<u8>,
    pub chip_type: u8,
    pub i2c_addr: u8,
    pub registers: Vec<u8>,
    pub ddm_cal: Option<DdmCalibration>,
    pub is_fallback: bool,
}

impl CalibrationBlob {
    pub fn chip_name(&self) -> &'static str {
        chip_name_for_type(self.chip_type)
    }
}

#[derive(Clone, Copy, Debug)]
struct ActiveBosa {
    chip_type: u8,
    i2c_addr: u8,
    ddm_cal: Option<DdmCalibration>,
}

#[derive(Clone, Copy, Debug)]
struct DdmSample {
    at: Instant,
    chip_type: u8,
    raw: Ux3326sRawDdm,
}

static APPLICATION: OnceLock<Mutex<NativeCalibrationApplication>> = OnceLock::new();
static LAST_DDM: OnceLock<Mutex<Option<DdmSample>>> = OnceLock::new();
static ACTIVE_BOSA: OnceLock<Mutex<ActiveBosa>> = OnceLock::new();

fn application_state() -> &'static Mutex<NativeCalibrationApplication> {
    APPLICATION.get_or_init(|| Mutex::new(Default::default()))
}

fn ddm_state() -> &'static Mutex<Option<DdmSample>> {
    LAST_DDM.get_or_init(|| Mutex::new(None))
}

fn active_bosa_state() -> &'static Mutex<ActiveBosa> {
    ACTIVE_BOSA.get_or_init(|| {
        Mutex::new(ActiveBosa {
            chip_type: CHIP_TYPE_UX3326,
            i2c_addr: UX3326S_ADDR_WRITE as u8,
            ddm_cal: None,
        })
    })
}

pub fn active_chip_name() -> &'static str {
    let chip_type = active_bosa_state()
        .lock()
        .map(|g| g.chip_type)
        .unwrap_or(CHIP_TYPE_UX3326);
    chip_name_for_type(chip_type)
}

fn reg_count_for_chip_type(chip_type: u8) -> usize {
    match chip_type {
        CHIP_TYPE_GN25L99 => GN25L99_REG_COUNT,
        CHIP_TYPE_TSO40201 => TSO40201_REG_COUNT,
        _ => CAL_REG_COUNT,
    }
}

pub const fn blob_len_for_chip_type(chip_type: u8) -> usize {
    match chip_type {
        CHIP_TYPE_UX3326 => CAL_UX3326_BLOB_BYTES,
        CHIP_TYPE_TSO40201 => CAL_TSO40201_BLOB_BYTES,
        CHIP_TYPE_GN25L99 => CAL_GN25L99_BLOB_BYTES,
        _ => CAL_GN25L99_BLOB_BYTES,
    }
}

fn resolve_blob_len(raw: &[u8]) -> io::Result<usize> {
    if raw.len() < CAL_MIN_BLOB_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "OLT BOSA calibration blob too short ({} < {} bytes)",
                raw.len(),
                CAL_MIN_BLOB_BYTES
            ),
        ));
    }
    let chip_type = raw[CAL_CHIP_TYPE_INDEX];
    let header_len = usize::from(u16::from_be_bytes([raw[0], raw[1]]));
    let blob_len = if header_len == 0 {
        if raw.iter().all(|&b| b == 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "OLT BOSA calibration blob is all zeros",
            ));
        }
        blob_len_for_chip_type(chip_type)
    } else {
        header_len
    };
    let min_len = CAL_MIN_BLOB_BYTES.max(CAL_REG_OFFSET + reg_count_for_chip_type(chip_type));
    if blob_len < min_len || blob_len > raw.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "OLT BOSA calibration blob length invalid (header={blob_len}, available={}, min={min_len})",
                raw.len()
            ),
        ));
    }
    Ok(blob_len)
}

/// Validates a `rtkoltbosa_k.bin` / `bosa_olt_calibration` blob and returns
/// `(chip_type, i2c_write_addr, register_slice)` matching stock `rtkoltbosa`:
/// - `0x01` (`UX3326`/`UX3326S`, default): 588 B (`0x024c`), 56 registers (`0x00..=0x37`)
/// - `0x14` (`TSO40201`): 628 B (`0x0274`), 96 registers (`0x00..=0x5f`)
/// - `0x0a` (`GN25L99`): 661 B (`0x0295`), 128 registers (`0x00..=0x7f`)
///
/// The checksum is the pure XOR of `raw[..blob_len]` excluding byte 2, matching
/// stock `rtkoltbosa` (`blob_len` from big-endian `raw[0..2]`). Trailing `0xff`
/// flash padding in 1024-byte `factory@0x4800` nvmem cells is ignored.
pub fn validate_calibration_blob_full(raw: &[u8]) -> io::Result<(u8, u8, Vec<u8>)> {
    let blob_len = resolve_blob_len(raw)?;
    let mut xor_sum = 0u8;
    for (idx, &byte) in raw[..blob_len].iter().enumerate() {
        if idx != CAL_CHECKSUM_INDEX {
            xor_sum ^= byte;
        }
    }
    if xor_sum != raw[CAL_CHECKSUM_INDEX] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "OLT BOSA calibration XOR checksum mismatch over {blob_len} bytes (got 0x{xor_sum:02x}, expected 0x{:02x})",
                raw[CAL_CHECKSUM_INDEX]
            ),
        ));
    }
    let chip_type = raw[CAL_CHIP_TYPE_INDEX];
    let i2c_addr = match raw[CAL_I2C_ADDR_INDEX] & 0xfe {
        0 => UX3326S_ADDR_WRITE as u8,
        addr => addr,
    };
    let count = reg_count_for_chip_type(chip_type);
    let registers = raw[CAL_REG_OFFSET..CAL_REG_OFFSET + count].to_vec();
    Ok((chip_type, i2c_addr, registers))
}

/// Validates a `rtkoltbosa_k.bin` / `bosa_olt_calibration` blob and extracts
/// the first 56-byte register payload (`buf[0x1c..0x54]`).
pub fn validate_calibration_blob(raw: &[u8]) -> io::Result<[u8; CAL_REG_COUNT]> {
    let (_, _, full) = validate_calibration_blob_full(raw)?;
    let mut regs = [0u8; CAL_REG_COUNT];
    regs.copy_from_slice(&full[..CAL_REG_COUNT]);
    Ok(regs)
}

pub fn load_factory_calibration() -> io::Result<CalibrationBlob> {
    // 1. Prefer the kernel DTS nvmem cell (`bosa_olt_calibration` @ ubi_factory+0x4800).
    if let Ok(dev) = CaneDevice::open() {
        if let Ok(raw) = dev.read_nvmem_calibration() {
            if let Ok((chip_type, i2c_addr, registers)) = validate_calibration_blob_full(&raw) {
                let ddm_cal = DdmCalibration::from_blob_header(&raw);
                return Ok(CalibrationBlob {
                    source: "nvmem:bosa_olt_calibration".into(),
                    raw,
                    chip_type,
                    i2c_addr,
                    registers,
                    ddm_cal,
                    is_fallback: false,
                });
            }
        }
    }
    // 2. Fall back to operator-placed calibration files.
    for path in CAL_FILE_CANDIDATES {
        if let Ok(raw) = fs::read(path) {
            if let Ok((chip_type, i2c_addr, registers)) = validate_calibration_blob_full(&raw) {
                let ddm_cal = DdmCalibration::from_blob_header(&raw);
                return Ok(CalibrationBlob {
                    source: (*path).into(),
                    raw,
                    chip_type,
                    i2c_addr,
                    registers,
                    ddm_cal,
                    is_fallback: false,
                });
            }
        }
    }
    // 3. Verified built-in default calibration registers (forces reg 0x04 = 0).
    let mut registers = UX3326S_DEFAULT_CAL;
    registers[0x04] = 0x00;
    Ok(CalibrationBlob {
        source: "builtin:ux3326s-default".into(),
        raw: registers.to_vec(),
        chip_type: CHIP_TYPE_UX3326,
        i2c_addr: UX3326S_ADDR_WRITE as u8,
        registers: registers.to_vec(),
        ddm_cal: None,
        is_fallback: true,
    })
}

pub fn load_calibration_file(path: &Path, offset: u64) -> io::Result<CalibrationBlob> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut raw = Vec::new();
    file.take(CAL_MAX_BYTES_FILE as u64).read_to_end(&mut raw)?;
    let (chip_type, i2c_addr, registers) = validate_calibration_blob_full(&raw)?;
    let ddm_cal = DdmCalibration::from_blob_header(&raw);
    Ok(CalibrationBlob {
        source: path.display().to_string(),
        raw,
        chip_type,
        i2c_addr,
        registers,
        ddm_cal,
        is_fallback: false,
    })
}

const CAL_MAX_BYTES_FILE: usize = 4096;

pub fn bosa_write_reg_at<B: CaneBus>(
    olt: &mut CaneOlt<B>,
    i2c_write_addr: u8,
    reg: u8,
    val: u8,
) -> io::Result<()> {
    if olt.read_reg(REG_I2C_ERR)? != 0 {
        olt.write_reg(REG_I2C_ERR, 1)?;
    }
    olt.write_reg(REG_I2C_BUS, 0)?;
    olt.write_reg(REG_I2C_DEV, u32::from(i2c_write_addr & 0xfe))?;
    olt.write_reg(REG_I2C_OFF, u32::from(reg))?;
    olt.write_reg(REG_I2C_TX, u32::from(val))?;
    olt.write_reg(REG_I2C_CMD, 1)?;

    for _ in 0..50 {
        if (olt.read_reg(REG_I2C_CMD)? & 1) == 0 {
            break;
        }
        olt.bus_mut().sleep(Duration::from_micros(200));
    }
    for _ in 0..50 {
        if olt.read_reg(REG_I2C_ERR)? == 0 {
            return Ok(());
        }
        olt.bus_mut().sleep(Duration::from_micros(200));
    }
    Err(io::Error::other(format!(
        "OLT BOSA I2C (0x{i2c_write_addr:02x}) write reg 0x{reg:02x} error"
    )))
}

pub fn bosa_read_reg_at<B: CaneBus>(
    olt: &mut CaneOlt<B>,
    i2c_write_addr: u8,
    reg: u8,
) -> io::Result<u8> {
    if olt.read_reg(REG_I2C_ERR)? != 0 {
        olt.write_reg(REG_I2C_ERR, 1)?;
    }
    olt.write_reg(REG_I2C_BUS, 0)?;
    olt.write_reg(REG_I2C_DEV, u32::from((i2c_write_addr & 0xfe) | 1))?;
    olt.write_reg(REG_I2C_OFF, u32::from(reg))?;
    olt.write_reg(REG_I2C_CMD, 1)?;

    for _ in 0..50 {
        if (olt.read_reg(REG_I2C_CMD)? & 1) == 0 {
            break;
        }
        olt.bus_mut().sleep(Duration::from_micros(200));
    }
    for _ in 0..50 {
        if olt.read_reg(REG_I2C_ERR)? == 0 {
            return Ok((olt.read_reg(REG_I2C_RX)? & 0xff) as u8);
        }
        olt.bus_mut().sleep(Duration::from_micros(200));
    }
    Err(io::Error::other(format!(
        "OLT BOSA I2C (0x{i2c_write_addr:02x}) read reg 0x{reg:02x} error"
    )))
}

/// Performs an atomic 2-byte I2C register read (`REG_I2C_CMD = 0x03`), matching
/// stock `libasicdrv.so` `drv_fpga_exti2c_read_word` / `libponrelay.so`
/// `drv_gpon_fpga_exti2c_read_word`, avoiding torn MSB/LSB ADC readbacks across
/// carry boundaries (e.g. `0x03ff <-> 0x0400`).
pub fn bosa_read_word_at<B: CaneBus>(
    olt: &mut CaneOlt<B>,
    i2c_write_addr: u8,
    reg: u8,
) -> io::Result<u16> {
    if olt.read_reg(REG_I2C_ERR)? != 0 {
        olt.write_reg(REG_I2C_ERR, 1)?;
    }
    olt.write_reg(REG_I2C_BUS, 0)?;
    olt.write_reg(REG_I2C_DEV, u32::from((i2c_write_addr & 0xfe) | 1))?;
    olt.write_reg(REG_I2C_OFF, u32::from(reg))?;
    olt.write_reg(REG_I2C_CMD, I2C_CMD_START | I2C_CMD_DATA_2BYTE)?;

    for _ in 0..50 {
        if (olt.read_reg(REG_I2C_CMD)? & I2C_CMD_START) == 0 {
            break;
        }
        olt.bus_mut().sleep(Duration::from_micros(200));
    }
    for _ in 0..50 {
        if olt.read_reg(REG_I2C_ERR)? == 0 {
            return Ok((olt.read_reg(REG_I2C_RX)? & 0xffff) as u16);
        }
        olt.bus_mut().sleep(Duration::from_micros(200));
    }
    Err(io::Error::other(format!(
        "OLT BOSA I2C (0x{i2c_write_addr:02x}) read word reg 0x{reg:02x} error"
    )))
}

/// Synchronizes GN25L99 software TX control (`reg 0x04`) with the requested
/// downlink laser state after `REG_TX_DISABLE (0x20)` has been written.
///
/// On hardware revisions where the physical GN25L99 `TX_DIS` pin remains held
/// high even when `REG_TX_DISABLE = 0` (`reg 0x17 & 0x07 == 0x06`: no hardware
/// TX fault, `TxDisPin = 1`, `TxShutdown = 1`), setting `reg 0x04 bit 0`
/// (`DIS_PIN_OVERRIDE`) cleanly enables the calibrated bias/mod loops while
/// preserving hardware eye-safety fault checks. Boards whose physical `TX_DIS`
/// pin already tracks `REG_TX_DISABLE` (`reg 0x17 bit 1 == 0`) or any real
/// hardware `TxFault` (`reg 0x17 bit 0 == 1`) are left untouched.
pub fn sync_laser_tx_state<B: CaneBus>(olt: &mut CaneOlt<B>, enabled: bool) -> io::Result<()> {
    let active = active_bosa_state()
        .lock()
        .map(|s| *s)
        .unwrap_or(ActiveBosa {
            chip_type: CHIP_TYPE_UX3326,
            i2c_addr: UX3326S_ADDR_WRITE as u8,
            ddm_cal: None,
        });
    sync_laser_tx_state_for(olt, active.chip_type, active.i2c_addr, enabled)
}

pub fn sync_laser_tx_state_for<B: CaneBus>(
    olt: &mut CaneOlt<B>,
    chip_type: u8,
    i2c_addr: u8,
    enabled: bool,
) -> io::Result<()> {
    if chip_type != CHIP_TYPE_GN25L99 {
        return Ok(());
    }

    if enabled {
        olt.bus_mut().sleep(Duration::from_millis(20));
        let status = bosa_read_reg_at(olt, i2c_addr, GN25L99_REG_TX_STATUS)?;
        if (status & GN25L99_TX_STATUS_LOW_MASK)
            == (GN25L99_TX_STATUS_DIS_PIN | GN25L99_TX_STATUS_SHUTDOWN)
        {
            let cur = bosa_read_reg_at(olt, i2c_addr, GN25L99_REG_TX_CTRL)?;
            let next = (cur & !GN25L99_TX_CTRL_SW_DISABLE_MASK) | GN25L99_TX_CTRL_DIS_PIN_OVERRIDE;
            bosa_write_reg_at(olt, i2c_addr, GN25L99_REG_TX_CTRL, next)?;
            olt.bus_mut().sleep(Duration::from_millis(20));
            let after = bosa_read_reg_at(olt, i2c_addr, GN25L99_REG_TX_STATUS)?;
            println!(
                "[+] GN25L99 physical TX_DIS pin held high with REG_TX_DISABLE=0 (reg 0x17=0x{status:02x}); enabled software TX override (reg 0x04=0x{next:02x}, reg 0x17=0x{after:02x})."
            );
        }
    } else {
        let cur = bosa_read_reg_at(olt, i2c_addr, GN25L99_REG_TX_CTRL)?;
        if (cur & GN25L99_TX_CTRL_DIS_PIN_OVERRIDE) != 0 {
            let next = cur & !GN25L99_TX_CTRL_DIS_PIN_OVERRIDE;
            bosa_write_reg_at(olt, i2c_addr, GN25L99_REG_TX_CTRL, next)?;
        }
    }
    Ok(())
}

pub fn ux3326s_write_reg<B: CaneBus>(olt: &mut CaneOlt<B>, reg: u8, val: u8) -> io::Result<()> {
    let addr = active_bosa_state()
        .lock()
        .map(|s| s.i2c_addr)
        .unwrap_or(UX3326S_ADDR_WRITE as u8);
    bosa_write_reg_at(olt, addr, reg, val)
}

pub fn ux3326s_read_reg<B: CaneBus>(olt: &mut CaneOlt<B>, reg: u8) -> io::Result<u8> {
    let addr = active_bosa_state()
        .lock()
        .map(|s| s.i2c_addr)
        .unwrap_or(UX3326S_ADDR_WRITE as u8);
    bosa_read_reg_at(olt, addr, reg)
}

/// Unlocks the UX3326S password registers and selects page 0.
pub fn unlock_ux3326s<B: CaneBus>(olt: &mut CaneOlt<B>) -> io::Result<()> {
    for &(reg, val) in &[
        (0x7bu8, 0x66u8),
        (0x7c, 0x99),
        (0x7d, 0x55),
        (0x7e, 0xaa),
        (0x7f, 0x00),
    ] {
        ux3326s_write_reg(olt, reg, val)?;
    }
    Ok(())
}

/// Programs a validated calibration register slice into the OLT BOSA driver IC:
/// - `GN25L99` (`0x0a`): direct 128-byte write (`0x00..=0x7f`), no UX3326 unlock.
/// - `TSO40201` (`0x14`): direct 96-byte write (`0x00..=0x5f`), no UX3326 unlock.
/// - `UX3326`/`UX3326S` (`0x01`/fallback): password unlock + page 0 + 56-byte write.
pub fn program_calibration<B: CaneBus>(
    olt: &mut CaneOlt<B>,
    blob: &CalibrationBlob,
    mut checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<NativeCalibrationApplication> {
    checkpoint()?;
    if let Ok(mut state) = active_bosa_state().lock() {
        *state = ActiveBosa {
            chip_type: blob.chip_type,
            i2c_addr: blob.i2c_addr,
            ddm_cal: blob.ddm_cal,
        };
    }
    if let Ok(mut ddm) = ddm_state().lock() {
        *ddm = None;
    }

    let needs_ux3326_unlock =
        blob.chip_type != CHIP_TYPE_GN25L99 && blob.chip_type != CHIP_TYPE_TSO40201;
    if needs_ux3326_unlock {
        for &(reg, val) in &[
            (0x7bu8, 0x66u8),
            (0x7c, 0x99),
            (0x7d, 0x55),
            (0x7e, 0xaa),
            (0x7f, 0x00),
        ] {
            bosa_write_reg_at(olt, blob.i2c_addr, reg, val)?;
        }
    }

    for (idx, &byte) in blob.registers.iter().enumerate() {
        checkpoint()?;
        let val = if blob.is_fallback && idx == 0x04 {
            0x00
        } else {
            byte
        };
        bosa_write_reg_at(olt, blob.i2c_addr, idx as u8, val)?;
    }
    olt.bus_mut().sleep(Duration::from_millis(50));
    checkpoint()?;

    let receipt = NativeCalibrationApplication {
        applied: true,
        sha256: Some(format!("{:x}", Sha256::digest(&blob.raw))),
        applied_unix: Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .min(u32::MAX as u64) as u32,
        ),
        register_writes: blob.registers.len() as u32,
        live_signature_verified: !blob.is_fallback,
        error: None,
    };
    if let Ok(mut state) = application_state().lock() {
        *state = receipt.clone();
    }
    Ok(receipt)
}

pub fn apply_factory<B: CaneBus>(
    olt: &mut CaneOlt<B>,
    checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<NativeCalibrationApplication> {
    let blob = load_factory_calibration()?;
    match program_calibration(olt, &blob, checkpoint) {
        Ok(receipt) => Ok(receipt),
        Err(error) => {
            if let Ok(mut state) = application_state().lock() {
                *state = NativeCalibrationApplication {
                    error: Some(error.to_string()),
                    ..Default::default()
                };
            }
            Err(error)
        }
    }
}

pub fn info() -> NativeCalibrationInfo {
    let factory = load_factory_calibration();
    let factory_table = match &factory {
        Ok(blob) => NativeCalibrationTable {
            source: blob.source.clone(),
            offset: if blob.is_fallback {
                0
            } else {
                CAL_REG_OFFSET as u32
            },
            size: blob.raw.len() as u32,
            payload_bytes: blob.registers.len() as u32,
            chip_id: Some(blob.chip_type),
            sha256: Some(format!("{:x}", Sha256::digest(&blob.raw))),
            valid: true,
            error: None,
        },
        Err(error) => NativeCalibrationTable {
            source: "nvmem:bosa_olt_calibration".into(),
            offset: CAL_REG_OFFSET as u32,
            size: 0,
            payload_bytes: CAL_REG_COUNT as u32,
            chip_id: None,
            sha256: None,
            valid: false,
            error: Some(error.to_string()),
        },
    };
    let mut applied = application_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    applied.applied &= factory_table.valid && applied.sha256 == factory_table.sha256;
    let profile = if factory_table.chip_id == Some(CHIP_TYPE_GN25L99)
        || super::fpga::detected_generation().is_some_and(|g| g.is_asic())
    {
        PlatformCalibrationProfile::Gn25l99Factory
    } else {
        PlatformCalibrationProfile::Ux3326sFactory
    };
    NativeCalibrationInfo {
        profile,
        can_apply: factory_table.valid,
        can_upload: false,
        can_select: false,
        factory_table,
        application: applied,
    }
}

fn scale_u16_wrapping(raw: u16, slope: u16, offset: i16) -> u16 {
    let scaled = ((f64::from(raw) * f64::from(slope)) / 256.0) as u32 as u16;
    scaled.wrapping_add(offset as u16)
}

fn convert_temperature(raw: u16, slope: u16, offset: i16) -> Option<f32> {
    if slope == 0 {
        return None;
    }
    let sff = scale_u16_wrapping(raw, slope, offset) as i16;
    let val = (f64::from(sff) / 256.0) as f32;
    val.is_finite().then_some(val)
}

fn convert_vcc(raw: u16, slope: u16, offset: i16) -> Option<f32> {
    if slope == 0 {
        return None;
    }
    let sff = scale_u16_wrapping(raw, slope, offset);
    let val = (f64::from(sff) * 0.0001) as f32;
    val.is_finite().then_some(val)
}

fn convert_bias(raw: u16, slope: u16, offset: i16) -> Option<f32> {
    if slope == 0 {
        return None;
    }
    let sff = scale_u16_wrapping(raw, slope, offset);
    let val = (f64::from(sff) * 0.002) as f32;
    val.is_finite().then_some(val)
}

fn convert_tx_power(raw: u16, slope: u16, offset: i16) -> Option<f32> {
    if slope == 0 {
        return None;
    }
    let lin = (f64::from(raw) * f64::from(slope)) / 256.0 + f64::from(offset);
    if lin > 0.0 {
        let dbm = 10.0 * lin.log10() - 40.0;
        dbm.is_finite().then_some(dbm as f32)
    } else {
        None
    }
}

/// Converts raw 16-bit BOSA ADC registers using the stock `rtkoltbosa`
/// calibration header formulas (`UX3326S`, `GN25L99`, and `TSO40201`).
pub fn convert_ddm(raw: Ux3326sRawDdm, cal: &DdmCalibration) -> CalibratedDdm {
    CalibratedDdm {
        temperature_celsius: convert_temperature(raw.temp_raw, cal.temp_slope, cal.temp_offset),
        vcc_voltage: convert_vcc(raw.vcc_raw, cal.vcc_slope, cal.vcc_offset),
        laser_bias_current_ma: convert_bias(raw.bias_raw, cal.bias_slope, cal.bias_offset),
        tx_power_dbm: convert_tx_power(raw.tx_power_raw, cal.tx_slope, cal.tx_offset),
    }
}

pub fn read_raw_ddm_for<B: CaneBus>(
    olt: &mut CaneOlt<B>,
    chip_type: u8,
    i2c_addr: u8,
) -> io::Result<Ux3326sRawDdm> {
    let regs = ddm_registers_for_chip_type(chip_type);
    if regs.select_page_zero {
        bosa_write_reg_at(olt, i2c_addr, 0x7f, 0x00)?;
    }
    Ok(Ux3326sRawDdm {
        temp_raw: bosa_read_word_at(olt, i2c_addr, regs.temp)?,
        vcc_raw: bosa_read_word_at(olt, i2c_addr, regs.vcc)?,
        bias_raw: bosa_read_word_at(olt, i2c_addr, regs.bias)?,
        tx_power_raw: bosa_read_word_at(olt, i2c_addr, regs.tx_power)?,
    })
}

pub fn read_raw_ddm<B: CaneBus>(olt: &mut CaneOlt<B>) -> io::Result<Ux3326sRawDdm> {
    let active = active_bosa_state()
        .lock()
        .map(|s| *s)
        .unwrap_or(ActiveBosa {
            chip_type: CHIP_TYPE_UX3326,
            i2c_addr: UX3326S_ADDR_WRITE as u8,
            ddm_cal: None,
        });
    let ddm = read_raw_ddm_for(olt, active.chip_type, active.i2c_addr)?;
    if let Ok(mut guard) = ddm_state().lock() {
        *guard = Some(DdmSample {
            at: Instant::now(),
            chip_type: active.chip_type,
            raw: ddm,
        });
    }
    Ok(ddm)
}

fn build_ddm_evidence(
    active: ActiveBosa,
    sample: Option<DdmSample>,
    now: Instant,
    bus_label: &str,
) -> ([Option<f32>; 4], BTreeMap<String, MeasurementEvidence>) {
    let chip_name = chip_name_for_type(active.chip_type);
    let regs = ddm_registers_for_chip_type(active.chip_type);
    let mut evidence = BTreeMap::new();
    let channels = [
        ("temperature_celsius", "C", regs.temp),
        ("vcc_voltage", "V", regs.vcc),
        ("laser_bias_current_ma", "mA", regs.bias),
        ("tx_power_dbm", "dBm", regs.tx_power),
    ];

    let sample = sample.filter(|s| s.chip_type == active.chip_type);
    let Some(sample) = sample else {
        for (field, unit, reg) in channels {
            let source = format!("{chip_name} {bus_label} reg 0x{reg:02x}/0x{:02x}", reg + 1);
            evidence.insert(
                field.into(),
                MeasurementEvidence::unavailable(&source, unit, "transceiver_sample_pending"),
            );
        }
        return ([None, None, None, None], evidence);
    };

    let age = now.saturating_duration_since(sample.at);
    if age > DDM_SAMPLE_MAX_AGE {
        for (field, unit, reg) in channels {
            let source = format!("{chip_name} {bus_label} reg 0x{reg:02x}/0x{:02x}", reg + 1);
            evidence.insert(
                field.into(),
                MeasurementEvidence::unavailable(&source, unit, "sample_expired"),
            );
        }
        return ([None, None, None, None], evidence);
    }

    let raws = [
        sample.raw.temp_raw,
        sample.raw.vcc_raw,
        sample.raw.bias_raw,
        sample.raw.tx_power_raw,
    ];

    let Some(cal) = active.ddm_cal else {
        for ((field, unit, reg), raw) in channels.into_iter().zip(raws) {
            let source = format!("{chip_name} {bus_label} reg 0x{reg:02x}/0x{:02x}", reg + 1);
            evidence.insert(
                field.into(),
                MeasurementEvidence::unavailable(
                    &source,
                    unit,
                    format!("uncalibrated_adc_raw=0x{raw:04x}"),
                ),
            );
        }
        return ([None, None, None, None], evidence);
    };

    let converted = convert_ddm(sample.raw, &cal);
    let values = [
        converted.temperature_celsius,
        converted.vcc_voltage,
        converted.laser_bias_current_ma,
        converted.tx_power_dbm,
    ];
    let slopes = [cal.temp_slope, cal.vcc_slope, cal.bias_slope, cal.tx_slope];
    let age_secs = age.as_secs();

    for (((field, unit, reg), raw), (val, slope)) in channels
        .into_iter()
        .zip(raws)
        .zip(values.into_iter().zip(slopes))
    {
        let source = format!("{chip_name} {bus_label} reg 0x{reg:02x}/0x{:02x}", reg + 1);
        let ev = if val.is_some() {
            let mut ev = MeasurementEvidence::observed(&source, unit, format!("0x{raw:04x}"));
            ev.age_seconds = Some(age_secs);
            ev
        } else {
            let reason = if slope == 0 {
                format!("channel_uncalibrated (raw=0x{raw:04x})")
            } else {
                format!("tx_power_non_positive (raw=0x{raw:04x})")
            };
            let mut ev = MeasurementEvidence::unavailable(&source, unit, reason);
            ev.raw = Some(format!("0x{raw:04x}"));
            ev.age_seconds = Some(age_secs);
            ev
        };
        evidence.insert(field.into(), ev);
    }

    (values, evidence)
}

pub fn snapshot_ddm_evidence() -> ([Option<f32>; 4], BTreeMap<String, MeasurementEvidence>) {
    let active = active_bosa_state()
        .lock()
        .map(|s| *s)
        .unwrap_or(ActiveBosa {
            chip_type: CHIP_TYPE_UX3326,
            i2c_addr: UX3326S_ADDR_WRITE as u8,
            ddm_cal: None,
        });
    let sample = ddm_state().lock().ok().and_then(|g| *g);
    let bus_label = if super::fpga::active_generation().is_asic() {
        "ASIC-I2C"
    } else {
        "FPGA-I2C"
    };
    build_ddm_evidence(active, sample, Instant::now(), bus_label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::tianyi_tyfza1::fpga::tests::MockCaneBus;

    static GLOBAL_BOSA_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    fn lock_global_bosa_test() -> std::sync::MutexGuard<'static, ()> {
        GLOBAL_BOSA_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn make_signed_blob(chip_type: u8, i2c_addr: u8, ddm_cal: DdmCalibration) -> Vec<u8> {
        let len = blob_len_for_chip_type(chip_type);
        let mut raw = vec![0u8; len];
        raw[0..2].copy_from_slice(&(len as u16).to_be_bytes());
        raw[CAL_CHIP_TYPE_INDEX] = chip_type;
        raw[CAL_I2C_ADDR_INDEX] = i2c_addr;
        raw[0x08..0x0a].copy_from_slice(&ddm_cal.tx_slope.to_be_bytes());
        raw[0x0a..0x0c].copy_from_slice(&ddm_cal.tx_offset.to_be_bytes());
        raw[0x0c..0x0e].copy_from_slice(&ddm_cal.rx_slope.to_be_bytes());
        raw[0x0e..0x10].copy_from_slice(&ddm_cal.rx_offset.to_be_bytes());
        raw[0x10..0x12].copy_from_slice(&ddm_cal.temp_slope.to_be_bytes());
        raw[0x12..0x14].copy_from_slice(&ddm_cal.temp_offset.to_be_bytes());
        raw[0x14..0x16].copy_from_slice(&ddm_cal.bias_slope.to_be_bytes());
        raw[0x16..0x18].copy_from_slice(&ddm_cal.bias_offset.to_be_bytes());
        raw[0x18..0x1a].copy_from_slice(&ddm_cal.vcc_slope.to_be_bytes());
        raw[0x1a..0x1c].copy_from_slice(&ddm_cal.vcc_offset.to_be_bytes());
        raw
    }

    fn sign_blob(raw: &mut [u8]) {
        let header_len = usize::from(u16::from_be_bytes([raw[0], raw[1]]));
        let len = if header_len != 0 {
            header_len
        } else {
            raw.len()
        };
        let mut xor_sum = 0u8;
        for (i, &b) in raw[..len].iter().enumerate() {
            if i != CAL_CHECKSUM_INDEX {
                xor_sum ^= b;
            }
        }
        raw[CAL_CHECKSUM_INDEX] = xor_sum;
    }

    struct I2cMock {
        inner: MockCaneBus,
        expected_addr: u32,
        i2c_regs: [u8; 256],
        last_cmd: u32,
        writes: Vec<(u8, u8)>,
        reads: Vec<u8>,
    }

    impl I2cMock {
        fn new() -> Self {
            Self::with_addr(UX3326S_ADDR_WRITE)
        }

        fn with_addr(expected_addr: u32) -> Self {
            Self {
                inner: MockCaneBus::new_ready(),
                expected_addr,
                i2c_regs: [0; 256],
                last_cmd: 0,
                writes: Vec::new(),
                reads: Vec::new(),
            }
        }
    }

    impl CaneBus for I2cMock {
        fn read_reg(&mut self, addr: u32) -> io::Result<u32> {
            if addr == REG_I2C_CMD || addr == REG_I2C_ERR {
                return Ok(0);
            }
            if addr == REG_I2C_RX {
                let off = (self.inner.read_reg(REG_I2C_OFF)? & 0xff) as u8;
                self.reads.push(off);
                let hi = self.i2c_regs[off as usize];
                if (self.last_cmd & I2C_CMD_DATA_2BYTE) != 0 {
                    let lo = self.i2c_regs[off.wrapping_add(1) as usize];
                    return Ok(u32::from(u16::from_be_bytes([hi, lo])));
                }
                return Ok(u32::from(hi));
            }
            self.inner.read_reg(addr)
        }
        fn write_reg(&mut self, addr: u32, val: u32) -> io::Result<()> {
            self.inner.write_reg(addr, val)?;
            if addr == REG_I2C_CMD {
                self.last_cmd = val;
            }
            if addr == REG_I2C_CMD
                && val == 1
                && self.inner.read_reg(REG_I2C_DEV)? == self.expected_addr
            {
                let off = (self.inner.read_reg(REG_I2C_OFF)? & 0xff) as u8;
                let data = (self.inner.read_reg(REG_I2C_TX)? & 0xff) as u8;
                self.i2c_regs[off as usize] = data;
                self.writes.push((off, data));
            }
            Ok(())
        }
        fn reset_pulse(&mut self, low_ms: u32, settle_ms: u32) -> io::Result<()> {
            self.inner.reset_pulse(low_ms, settle_ms)
        }
        fn sleep(&mut self, _: Duration) {}
    }

    #[test]
    fn calibration_blob_xor_checksum_validates_and_rejects_corruption() {
        let mut blob = vec![0u8; CAL_GN25L99_BLOB_BYTES];
        blob[CAL_REG_OFFSET..CAL_REG_OFFSET + CAL_REG_COUNT].copy_from_slice(&UX3326S_DEFAULT_CAL);
        sign_blob(&mut blob);

        let parsed = validate_calibration_blob(&blob).unwrap();
        assert_eq!(parsed, UX3326S_DEFAULT_CAL);

        blob[CAL_REG_OFFSET + 5] ^= 0x01;
        assert!(validate_calibration_blob(&blob).is_err());
        assert!(validate_calibration_blob(&blob[..100]).is_err());
        assert!(validate_calibration_blob(&vec![0xffu8; 1024]).is_err());
        assert!(validate_calibration_blob(&vec![0x00u8; 1024]).is_err());
    }

    #[test]
    fn ux3326_588_byte_and_factory_ff_padded_blobs_validate_and_program_at_0xc6() {
        let _guard = lock_global_bosa_test();
        let cal = DdmCalibration {
            tx_slope: 0x0152,
            tx_offset: 0,
            rx_slope: 0x0100,
            rx_offset: 0,
            temp_slope: 0x01ec,
            temp_offset: -29506,
            bias_slope: 0x014a,
            bias_offset: 0,
            vcc_slope: 0x00ed,
            vcc_offset: 0,
        };
        let mut raw = make_signed_blob(CHIP_TYPE_UX3326, 0xc6, cal);
        assert_eq!(raw.len(), 588);
        assert_eq!(&raw[0..2], &[0x02, 0x4c]);
        raw[CAL_REG_OFFSET..CAL_REG_OFFSET + CAL_REG_COUNT].copy_from_slice(&UX3326S_DEFAULT_CAL);
        sign_blob(&mut raw);

        // Standalone 588-byte /var/config/rtkoltbosa_k.bin validates cleanly.
        let (chip_type, i2c_addr, regs) = validate_calibration_blob_full(&raw).unwrap();
        assert_eq!(chip_type, CHIP_TYPE_UX3326);
        assert_eq!(i2c_addr, 0xc6);
        assert_eq!(regs, UX3326S_DEFAULT_CAL);

        // 1024-byte factory@0x4800 cell with 436 trailing 0xff padding bytes also validates
        // (regression check: fixed 661-byte XOR previously included 73 odd 0xff bytes).
        let mut factory_cell = raw.clone();
        factory_cell.resize(1024, 0xff);
        let (padded_chip, padded_addr, padded_regs) =
            validate_calibration_blob_full(&factory_cell).unwrap();
        assert_eq!(padded_chip, CHIP_TYPE_UX3326);
        assert_eq!(padded_addr, 0xc6);
        assert_eq!(padded_regs, UX3326S_DEFAULT_CAL);

        // Truncated 587-byte file must be rejected.
        assert!(validate_calibration_blob_full(&raw[..587]).is_err());

        // Programming UX3326 with i2c_addr=0xc6 writes unlock + 56 regs to 0xc6.
        let mut olt = CaneOlt::new(I2cMock::with_addr(0xc6));
        let blob = CalibrationBlob {
            source: "nvmem:bosa_olt_calibration".into(),
            raw: factory_cell,
            chip_type: padded_chip,
            i2c_addr: padded_addr,
            registers: padded_regs,
            ddm_cal: Some(cal),
            is_fallback: false,
        };
        let receipt = program_calibration(&mut olt, &blob, || Ok(())).unwrap();
        assert_eq!(receipt.register_writes, 56);
        assert_eq!(olt.bus().i2c_regs[0x7b], 0x66);
        assert_eq!(olt.bus().i2c_regs[0x00], UX3326S_DEFAULT_CAL[0]);
        assert_eq!(olt.bus().i2c_regs[0x37], UX3326S_DEFAULT_CAL[55]);
    }

    #[test]
    fn tso40201_628_byte_and_gn25l99_661_byte_factory_ff_padded_blobs_validate() {
        let cal = DdmCalibration::default();

        // TSO40201: 628 B (0x0274), 96 registers, both raw and 1024 B 0xff-padded.
        let mut tso = make_signed_blob(CHIP_TYPE_TSO40201, 0xd0, cal);
        assert_eq!(tso.len(), 628);
        assert_eq!(&tso[0..2], &[0x02, 0x74]);
        tso[CAL_REG_OFFSET + 95] = 0x5a;
        sign_blob(&mut tso);
        let mut tso_padded = tso.clone();
        tso_padded.resize(1024, 0xff);
        let (ct, addr, regs) = validate_calibration_blob_full(&tso_padded).unwrap();
        assert_eq!(ct, CHIP_TYPE_TSO40201);
        assert_eq!(addr, 0xd0);
        assert_eq!(regs.len(), TSO40201_REG_COUNT);
        assert_eq!(regs[95], 0x5a);
        assert!(validate_calibration_blob_full(&tso[..627]).is_err());

        // GN25L99: 661 B (0x0295), 128 registers, padded to 1024 B with 363 odd 0xff bytes.
        let mut gn = make_signed_blob(CHIP_TYPE_GN25L99, 0xd0, cal);
        assert_eq!(gn.len(), 661);
        assert_eq!(&gn[0..2], &[0x02, 0x95]);
        gn[CAL_REG_OFFSET + 127] = 0xa5;
        sign_blob(&mut gn);
        let mut gn_padded = gn.clone();
        gn_padded.resize(1024, 0xff);
        let (ct, addr, regs) = validate_calibration_blob_full(&gn_padded).unwrap();
        assert_eq!(ct, CHIP_TYPE_GN25L99);
        assert_eq!(addr, 0xd0);
        assert_eq!(regs.len(), GN25L99_REG_COUNT);
        assert_eq!(regs[127], 0xa5);
        // Truncated GN25L99 blob (600 < 661 declared in header) must be rejected.
        assert!(validate_calibration_blob_full(&gn[..600]).is_err());
    }

    #[test]
    fn ux3326s_i2c_unlock_and_program_execute_exact_sequence() {
        let _guard = lock_global_bosa_test();
        let mut olt = CaneOlt::new(I2cMock::new());
        let blob = CalibrationBlob {
            source: "test".into(),
            raw: UX3326S_DEFAULT_CAL.to_vec(),
            chip_type: CHIP_TYPE_UX3326,
            i2c_addr: UX3326S_ADDR_WRITE as u8,
            registers: UX3326S_DEFAULT_CAL.to_vec(),
            ddm_cal: None,
            is_fallback: true,
        };
        let receipt = program_calibration(&mut olt, &blob, || Ok(())).unwrap();
        assert!(receipt.applied);
        assert_eq!(receipt.register_writes, 56);
        assert_eq!(olt.bus().i2c_regs[0x7b], 0x66);
        assert_eq!(olt.bus().i2c_regs[0x7e], 0xaa);
        assert_eq!(olt.bus().i2c_regs[0x00], 0x0d);
        assert_eq!(olt.bus().i2c_regs[0x37], 0x20);

        // UX3326S ADC register map: 0x2e=temp, 0x30=vcc, 0x32=bias, 0x34=tx_power.
        olt.bus_mut().i2c_regs[0x2e] = 0x26;
        olt.bus_mut().i2c_regs[0x2f] = 0x80;
        let ddm = read_raw_ddm(&mut olt).unwrap();
        assert_eq!(ddm.temp_raw, 0x2680);
        assert_eq!(ddm.vcc_raw, 0x2401);
        assert_eq!(ddm.bias_raw, 0x0299);
        assert_eq!(ddm.tx_power_raw, 0x0372);

        // Fallback calibration has no DDMI header, so floats stay None honestly.
        let (values, ev) = snapshot_ddm_evidence();
        assert_eq!(values, [None, None, None, None]);
        assert_eq!(
            ev["temperature_celsius"].reason.as_deref(),
            Some("uncalibrated_adc_raw=0x2680")
        );
    }

    #[test]
    fn gn25l99_calibration_writes_full_128_bytes_without_ux3326_unlock() {
        let _guard = lock_global_bosa_test();
        let cal = DdmCalibration {
            tx_slope: 0x0300,
            tx_offset: 0,
            rx_slope: 0x0100,
            rx_offset: 0,
            temp_slope: 0x0100,
            temp_offset: -25600,
            bias_slope: 0x0180,
            bias_offset: 0,
            vcc_slope: 0x0100,
            vcc_offset: 0,
        };
        let mut raw = make_signed_blob(CHIP_TYPE_GN25L99, 0xd0, cal);
        raw[CAL_REG_OFFSET] = 0x0c;
        raw[CAL_REG_OFFSET + 0x38] = 0x53;
        raw[CAL_REG_OFFSET + 0x6a] = 0x21;
        raw[CAL_REG_OFFSET + 0x73] = 0x80;
        sign_blob(&mut raw);

        let (chip_type, i2c_addr, regs) = validate_calibration_blob_full(&raw).unwrap();
        let parsed_cal = DdmCalibration::from_blob_header(&raw).unwrap();
        assert_eq!(chip_type, CHIP_TYPE_GN25L99);
        assert_eq!(i2c_addr, 0xd0);
        assert_eq!(regs.len(), GN25L99_REG_COUNT);
        assert_eq!(parsed_cal, cal);

        let mut olt = CaneOlt::new(I2cMock::new());
        let blob = CalibrationBlob {
            source: "test-gn25l99".into(),
            raw,
            chip_type,
            i2c_addr,
            registers: regs,
            ddm_cal: Some(parsed_cal),
            is_fallback: false,
        };
        let receipt = program_calibration(&mut olt, &blob, || Ok(())).unwrap();
        assert_eq!(receipt.register_writes, 128);
        // Must NOT have sent UX3326 unlock password bytes to 0x7b..0x7e.
        assert!(!olt.bus().writes.iter().any(|&(r, v)| r == 0x7b && v == 0x66));
        assert_eq!(olt.bus().i2c_regs[0x00], 0x0c);
        assert_eq!(olt.bus().i2c_regs[0x38], 0x53);
        assert_eq!(olt.bus().i2c_regs[0x6a], 0x21);
        assert_eq!(olt.bus().i2c_regs[0x73], 0x80);

        // Populate GN25L99 ADC registers: 0x66=temp, 0x70=vcc, 0x6a=bias, 0x6c=tx_power.
        olt.bus_mut().i2c_regs[0x66..0x68].copy_from_slice(&35840u16.to_be_bytes()); // 35840 - 25600 = 10240 -> 40.0 C
        olt.bus_mut().i2c_regs[0x70..0x72].copy_from_slice(&33000u16.to_be_bytes()); // 3.3000 V
        olt.bus_mut().i2c_regs[0x6a..0x6c].copy_from_slice(&10000u16.to_be_bytes()); // 15000 * 0.002 = 30.0 mA
        olt.bus_mut().i2c_regs[0x6c..0x6e].copy_from_slice(&3333u16.to_be_bytes()); // ~9999 -> ~0.0 dBm
        olt.bus_mut().reads.clear();

        let ddm = read_raw_ddm(&mut olt).unwrap();
        // GN25L99 uses atomic 2-byte I2C burst reads per 16-bit ADC register pair.
        assert_eq!(olt.bus().reads, vec![0x66, 0x70, 0x6a, 0x6c]);
        assert_eq!(ddm.temp_raw, 35840);
        assert_eq!(ddm.vcc_raw, 33000);
        assert_eq!(ddm.bias_raw, 10000);
        assert_eq!(ddm.tx_power_raw, 3333);

        let (values, ev) = snapshot_ddm_evidence();
        assert!((values[0].unwrap() - 40.0).abs() < 0.01);
        assert!((values[1].unwrap() - 3.30).abs() < 0.001);
        assert!((values[2].unwrap() - 30.0).abs() < 0.01);
        assert!(values[3].unwrap().abs() < 0.01);
        assert_eq!(ev["temperature_celsius"].reason, None);
        assert_eq!(
            ev["temperature_celsius"].source,
            "GN25L99 FPGA-I2C reg 0x66/0x67"
        );
        assert_eq!(ev["tx_power_dbm"].source, "GN25L99 FPGA-I2C reg 0x6c/0x6d");
    }

    #[test]
    fn tso40201_reads_chip_specific_registers_without_page_select() {
        let mut olt = CaneOlt::new(I2cMock::new());
        olt.bus_mut().i2c_regs[0x26..0x28].copy_from_slice(&0x1234u16.to_be_bytes());
        olt.bus_mut().i2c_regs[0x32..0x34].copy_from_slice(&0x80e8u16.to_be_bytes());
        olt.bus_mut().i2c_regs[0x2a..0x2c].copy_from_slice(&0x3a98u16.to_be_bytes());
        olt.bus_mut().i2c_regs[0x2c..0x2e].copy_from_slice(&0x07d0u16.to_be_bytes());

        let ddm = read_raw_ddm_for(&mut olt, CHIP_TYPE_TSO40201, 0xd0).unwrap();
        assert!(olt.bus().writes.is_empty());
        // TSO40201 uses atomic 2-byte I2C burst reads per 16-bit ADC register pair.
        assert_eq!(olt.bus().reads, vec![0x26, 0x32, 0x2a, 0x2c]);
        assert_eq!(ddm.temp_raw, 0x1234);
        assert_eq!(ddm.vcc_raw, 0x80e8);
        assert_eq!(ddm.bias_raw, 0x3a98);
        assert_eq!(ddm.tx_power_raw, 0x07d0);
    }

    #[test]
    fn ddm_conversion_handles_negative_temp_non_positive_tx_and_expiry() {
        let cal = DdmCalibration {
            tx_slope: 0x0100,
            tx_offset: -50,
            rx_slope: 0,
            rx_offset: 0,
            temp_slope: 0x0100,
            temp_offset: -2560, // -10.0 C offset
            bias_slope: 0x0100,
            bias_offset: 0,
            vcc_slope: 0x0100,
            vcc_offset: 0,
        };
        let raw = Ux3326sRawDdm {
            temp_raw: 1280, // +5.0 - 10.0 = -5.0 C
            vcc_raw: 32500, // 3.25 V
            bias_raw: 0,    // 0.0 mA
            tx_power_raw: 10, // 10 - 50 = -40 <= 0 -> None
        };
        let conv = convert_ddm(raw, &cal);
        assert!((conv.temperature_celsius.unwrap() - (-5.0)).abs() < 0.01);
        assert!((conv.vcc_voltage.unwrap() - 3.25).abs() < 0.001);
        assert_eq!(conv.laser_bias_current_ma, Some(0.0));
        assert_eq!(conv.tx_power_dbm, None);

        let now = Instant::now();
        let active = ActiveBosa {
            chip_type: CHIP_TYPE_GN25L99,
            i2c_addr: 0xd0,
            ddm_cal: Some(cal),
        };
        let fresh = DdmSample {
            at: now,
            chip_type: CHIP_TYPE_GN25L99,
            raw,
        };
        let (vals, ev) = build_ddm_evidence(
            active,
            Some(fresh),
            now + Duration::from_secs(3),
            "ASIC-I2C",
        );
        assert!(vals[0].is_some());
        assert!(vals[3].is_none());
        assert_eq!(ev["temperature_celsius"].age_seconds, Some(3));
        assert_eq!(
            ev["temperature_celsius"].source,
            "GN25L99 ASIC-I2C reg 0x66/0x67"
        );
        assert!(ev["tx_power_dbm"]
            .reason
            .as_deref()
            .unwrap()
            .starts_with("tx_power_non_positive"));

        // Sample older than DDM_SAMPLE_MAX_AGE must expire cleanly.
        let (expired_vals, expired_ev) = build_ddm_evidence(
            active,
            Some(fresh),
            now + DDM_SAMPLE_MAX_AGE + Duration::from_secs(1),
            "ASIC-I2C",
        );
        assert_eq!(expired_vals, [None, None, None, None]);
        assert_eq!(
            expired_ev["temperature_celsius"].reason.as_deref(),
            Some("sample_expired")
        );
    }

    #[test]
    fn gn25l99_sync_laser_tx_overrides_stuck_tx_dis_pin_without_bypassing_faults() {
        // 1. Physical TX_DIS stuck high (reg 0x17 = 0x06: TxDisPin=1, TxShutdown=1, TxFault=0):
        //    enable sets reg 0x04 bit 0; disable clears it back to 0x00.
        let mut olt = CaneOlt::new(I2cMock::with_addr(0xd0));
        olt.bus_mut().i2c_regs[GN25L99_REG_TX_CTRL as usize] = 0x00;
        olt.bus_mut().i2c_regs[GN25L99_REG_TX_STATUS as usize] = 0x06;
        sync_laser_tx_state_for(&mut olt, CHIP_TYPE_GN25L99, 0xd0, true).unwrap();
        assert_eq!(olt.bus().i2c_regs[GN25L99_REG_TX_CTRL as usize], 0x01);
        assert_eq!(olt.bus().writes, vec![(GN25L99_REG_TX_CTRL, 0x01)]);

        sync_laser_tx_state_for(&mut olt, CHIP_TYPE_GN25L99, 0xd0, false).unwrap();
        assert_eq!(olt.bus().i2c_regs[GN25L99_REG_TX_CTRL as usize], 0x00);

        // 2. Normal working hardware TX_DIS pin (reg 0x17 = 0x18): untouched.
        let mut normal = CaneOlt::new(I2cMock::with_addr(0xd0));
        normal.bus_mut().i2c_regs[GN25L99_REG_TX_CTRL as usize] = 0x00;
        normal.bus_mut().i2c_regs[GN25L99_REG_TX_STATUS as usize] = 0x18;
        sync_laser_tx_state_for(&mut normal, CHIP_TYPE_GN25L99, 0xd0, true).unwrap();
        assert!(normal.bus().writes.is_empty());

        // 3. Real hardware TxFault (reg 0x17 = 0x07): MUST NOT override eye-safety shutdown.
        let mut fault = CaneOlt::new(I2cMock::with_addr(0xd0));
        fault.bus_mut().i2c_regs[GN25L99_REG_TX_CTRL as usize] = 0x00;
        fault.bus_mut().i2c_regs[GN25L99_REG_TX_STATUS as usize] = 0x07;
        sync_laser_tx_state_for(&mut fault, CHIP_TYPE_GN25L99, 0xd0, true).unwrap();
        assert!(fault.bus().writes.is_empty());
    }
}
