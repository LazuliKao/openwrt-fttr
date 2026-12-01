//! UX3326S downlink optical transceiver control via the Cane FPGA internal I2C
//! master (`0x70..0x7d`), factory calibration (`bosa_olt_calibration` /
//! `rtkoltbosa_k.bin`), and honest raw DDM telemetry.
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
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const REG_I2C_BUS: u32 = 0x70;
const REG_I2C_ERR: u32 = 0x78;
const REG_I2C_CMD: u32 = 0x79;
const REG_I2C_DEV: u32 = 0x7a;
const REG_I2C_OFF: u32 = 0x7b;
const REG_I2C_RX: u32 = 0x7c;
const REG_I2C_TX: u32 = 0x7d;

const UX3326S_ADDR_WRITE: u32 = 0xd0;
const UX3326S_ADDR_READ: u32 = 0xd1;

pub const CHIP_TYPE_UX3326: u8 = 0x01;
pub const CHIP_TYPE_GN25L99: u8 = 0x0a;
pub const CHIP_TYPE_TSO40201: u8 = 0x14;

pub const CAL_MIN_BLOB_BYTES: usize = 0x295;
pub const CAL_REG_OFFSET: usize = 0x1c;
pub const CAL_REG_COUNT: usize = 56;
pub const GN25L99_REG_COUNT: usize = 128;
pub const TSO40201_REG_COUNT: usize = 96;
const CAL_CHECKSUM_INDEX: usize = 2;
const CAL_CHIP_TYPE_INDEX: usize = 3;
const CAL_I2C_ADDR_INDEX: usize = 4;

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

#[derive(Clone, Debug)]
pub struct CalibrationBlob {
    pub source: String,
    pub raw: Vec<u8>,
    pub chip_type: u8,
    pub i2c_addr: u8,
    pub registers: Vec<u8>,
    pub is_fallback: bool,
}

impl CalibrationBlob {
    pub fn chip_name(&self) -> &'static str {
        match self.chip_type {
            CHIP_TYPE_GN25L99 => "GN25L99",
            CHIP_TYPE_TSO40201 => "TSO40201",
            _ => "UX3326S",
        }
    }
}

static APPLICATION: OnceLock<Mutex<NativeCalibrationApplication>> = OnceLock::new();
static LAST_DDM: OnceLock<Mutex<Option<Ux3326sRawDdm>>> = OnceLock::new();
static ACTIVE_BOSA: OnceLock<Mutex<(u8, u8)>> = OnceLock::new();

fn application_state() -> &'static Mutex<NativeCalibrationApplication> {
    APPLICATION.get_or_init(|| Mutex::new(Default::default()))
}

fn ddm_state() -> &'static Mutex<Option<Ux3326sRawDdm>> {
    LAST_DDM.get_or_init(|| Mutex::new(None))
}

fn active_bosa_state() -> &'static Mutex<(u8, u8)> {
    ACTIVE_BOSA.get_or_init(|| Mutex::new((CHIP_TYPE_UX3326, UX3326S_ADDR_WRITE as u8)))
}

pub fn active_chip_name() -> &'static str {
    let chip_type = active_bosa_state()
        .lock()
        .map(|g| g.0)
        .unwrap_or(CHIP_TYPE_UX3326);
    match chip_type {
        CHIP_TYPE_GN25L99 => "GN25L99",
        CHIP_TYPE_TSO40201 => "TSO40201",
        _ => "UX3326S",
    }
}

fn reg_count_for_chip_type(chip_type: u8) -> usize {
    match chip_type {
        CHIP_TYPE_GN25L99 => GN25L99_REG_COUNT,
        CHIP_TYPE_TSO40201 => TSO40201_REG_COUNT,
        _ => CAL_REG_COUNT,
    }
}

/// Validates a `rtkoltbosa_k.bin` / `bosa_olt_calibration` blob and returns
/// `(chip_type, i2c_write_addr, register_slice)` matching stock `rtkoltbosa`:
/// - `0x0a` (`GN25L99`): 128 registers (`0x00..=0x7f`)
/// - `0x14` (`TSO40201`): 96 registers (`0x00..=0x5f`)
/// - `0x01` (`UX3326`/`UX3326S`, default): 56 registers (`0x00..=0x37`)
pub fn validate_calibration_blob_full(raw: &[u8]) -> io::Result<(u8, u8, Vec<u8>)> {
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
    let mut xor_sum = 0u8;
    for (idx, &byte) in raw[..CAL_MIN_BLOB_BYTES].iter().enumerate() {
        if idx != CAL_CHECKSUM_INDEX {
            xor_sum ^= byte;
        }
    }
    if xor_sum != raw[CAL_CHECKSUM_INDEX] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "OLT BOSA calibration XOR checksum mismatch (got 0x{xor_sum:02x}, expected 0x{:02x})",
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
                return Ok(CalibrationBlob {
                    source: "nvmem:bosa_olt_calibration".into(),
                    raw,
                    chip_type,
                    i2c_addr,
                    registers,
                    is_fallback: false,
                });
            }
        }
    }
    // 2. Fall back to operator-placed calibration files.
    for path in CAL_FILE_CANDIDATES {
        if let Ok(raw) = fs::read(path) {
            if let Ok((chip_type, i2c_addr, registers)) = validate_calibration_blob_full(&raw) {
                return Ok(CalibrationBlob {
                    source: (*path).into(),
                    raw,
                    chip_type,
                    i2c_addr,
                    registers,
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
    Ok(CalibrationBlob {
        source: path.display().to_string(),
        raw,
        chip_type,
        i2c_addr,
        registers,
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

pub fn ux3326s_write_reg<B: CaneBus>(olt: &mut CaneOlt<B>, reg: u8, val: u8) -> io::Result<()> {
    let addr = active_bosa_state()
        .lock()
        .map(|s| s.1)
        .unwrap_or(UX3326S_ADDR_WRITE as u8);
    bosa_write_reg_at(olt, addr, reg, val)
}

pub fn ux3326s_read_reg<B: CaneBus>(olt: &mut CaneOlt<B>, reg: u8) -> io::Result<u8> {
    let addr = active_bosa_state()
        .lock()
        .map(|s| s.1)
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
        *state = (blob.chip_type, blob.i2c_addr);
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
    NativeCalibrationInfo {
        profile: PlatformCalibrationProfile::Ux3326sFactory,
        can_apply: factory_table.valid,
        can_upload: false,
        can_select: false,
        factory_table,
        application: applied,
    }
}

pub fn read_raw_ddm<B: CaneBus>(olt: &mut CaneOlt<B>) -> io::Result<Ux3326sRawDdm> {
    let (chip_type, i2c_addr) = active_bosa_state()
        .lock()
        .map(|s| *s)
        .unwrap_or((CHIP_TYPE_UX3326, UX3326S_ADDR_WRITE as u8));
    if chip_type != CHIP_TYPE_GN25L99 && chip_type != CHIP_TYPE_TSO40201 {
        bosa_write_reg_at(olt, i2c_addr, 0x7f, 0x00)?;
    }
    let read_u16 = |olt: &mut CaneOlt<B>, hi_reg: u8, lo_reg: u8| -> io::Result<u16> {
        let hi = bosa_read_reg_at(olt, i2c_addr, hi_reg)?;
        let lo = bosa_read_reg_at(olt, i2c_addr, lo_reg)?;
        Ok(u16::from_be_bytes([hi, lo]))
    };
    let ddm = Ux3326sRawDdm {
        bias_raw: read_u16(olt, 0x30, 0x31)?,
        temp_raw: read_u16(olt, 0x32, 0x33)?,
        tx_power_raw: read_u16(olt, 0x34, 0x35)?,
        vcc_raw: read_u16(olt, 0x36, 0x37)?,
    };
    if let Ok(mut guard) = ddm_state().lock() {
        *guard = Some(ddm);
    }
    Ok(ddm)
}

pub fn snapshot_ddm_evidence() -> ([Option<f32>; 4], BTreeMap<String, MeasurementEvidence>) {
    let raw = ddm_state().lock().ok().and_then(|g| *g);
    let source = format!("{} FPGA-I2C", active_chip_name());
    let mut evidence = BTreeMap::new();
    // Report raw ADC evidence honestly without fabricating uncalibrated floats.
    match raw {
        Some(ddm) => {
            evidence.insert(
                "temperature_celsius".into(),
                MeasurementEvidence::unavailable(
                    &source,
                    "C",
                    format!("uncalibrated_adc_raw=0x{:04x}", ddm.temp_raw),
                ),
            );
            evidence.insert(
                "vcc_voltage".into(),
                MeasurementEvidence::unavailable(
                    &source,
                    "V",
                    format!("uncalibrated_adc_raw=0x{:04x}", ddm.vcc_raw),
                ),
            );
            evidence.insert(
                "laser_bias_current_ma".into(),
                MeasurementEvidence::unavailable(
                    &source,
                    "mA",
                    format!("uncalibrated_adc_raw=0x{:04x}", ddm.bias_raw),
                ),
            );
            evidence.insert(
                "tx_power_dbm".into(),
                MeasurementEvidence::unavailable(
                    &source,
                    "dBm",
                    format!("uncalibrated_adc_raw=0x{:04x}", ddm.tx_power_raw),
                ),
            );
        }
        None => {
            for (field, unit) in [
                ("temperature_celsius", "C"),
                ("vcc_voltage", "V"),
                ("laser_bias_current_ma", "mA"),
                ("tx_power_dbm", "dBm"),
            ] {
                evidence.insert(
                    field.into(),
                    MeasurementEvidence::unavailable(
                        &source,
                        unit,
                        "transceiver_sample_pending",
                    ),
                );
            }
        }
    }
    ([None, None, None, None], evidence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::tianyi_tyfza1::fpga::tests::MockCaneBus;

    #[test]
    fn calibration_blob_xor_checksum_validates_and_rejects_corruption() {
        let mut blob = vec![0u8; CAL_MIN_BLOB_BYTES];
        blob[CAL_REG_OFFSET..CAL_REG_OFFSET + CAL_REG_COUNT].copy_from_slice(&UX3326S_DEFAULT_CAL);
        let mut xor_sum = 0u8;
        for (i, &b) in blob.iter().enumerate() {
            if i != CAL_CHECKSUM_INDEX {
                xor_sum ^= b;
            }
        }
        blob[CAL_CHECKSUM_INDEX] = xor_sum;

        let parsed = validate_calibration_blob(&blob).unwrap();
        assert_eq!(parsed, UX3326S_DEFAULT_CAL);

        blob[CAL_REG_OFFSET + 5] ^= 0x01;
        assert!(validate_calibration_blob(&blob).is_err());
        assert!(validate_calibration_blob(&blob[..100]).is_err());
    }

    #[test]
    fn ux3326s_i2c_unlock_and_program_execute_exact_sequence() {
        struct I2cMock {
            inner: MockCaneBus,
            i2c_regs: [u8; 256],
        }
        impl CaneBus for I2cMock {
            fn read_reg(&mut self, addr: u32) -> io::Result<u32> {
                if addr == REG_I2C_CMD || addr == REG_I2C_ERR {
                    return Ok(0);
                }
                if addr == REG_I2C_RX {
                    let off = (self.inner.read_reg(REG_I2C_OFF)? & 0xff) as usize;
                    return Ok(u32::from(self.i2c_regs[off]));
                }
                self.inner.read_reg(addr)
            }
            fn write_reg(&mut self, addr: u32, val: u32) -> io::Result<()> {
                self.inner.write_reg(addr, val)?;
                if addr == REG_I2C_CMD
                    && val == 1
                    && self.inner.read_reg(REG_I2C_DEV)? == UX3326S_ADDR_WRITE
                {
                    let off = (self.inner.read_reg(REG_I2C_OFF)? & 0xff) as usize;
                    let data = (self.inner.read_reg(REG_I2C_TX)? & 0xff) as u8;
                    self.i2c_regs[off] = data;
                }
                Ok(())
            }
            fn reset_pulse(&mut self, low_ms: u32, settle_ms: u32) -> io::Result<()> {
                self.inner.reset_pulse(low_ms, settle_ms)
            }
            fn sleep(&mut self, _: Duration) {}
        }

        let mut olt = CaneOlt::new(I2cMock {
            inner: MockCaneBus::new_ready(),
            i2c_regs: [0; 256],
        });
        let blob = CalibrationBlob {
            source: "test".into(),
            raw: UX3326S_DEFAULT_CAL.to_vec(),
            chip_type: CHIP_TYPE_UX3326,
            i2c_addr: UX3326S_ADDR_WRITE as u8,
            registers: UX3326S_DEFAULT_CAL.to_vec(),
            is_fallback: true,
        };
        let receipt = program_calibration(&mut olt, &blob, || Ok(())).unwrap();
        assert!(receipt.applied);
        assert_eq!(receipt.register_writes, 56);
        assert_eq!(olt.bus().i2c_regs[0x7b], 0x66);
        assert_eq!(olt.bus().i2c_regs[0x7e], 0xaa);
        assert_eq!(olt.bus().i2c_regs[0x00], 0x0d);
        assert_eq!(olt.bus().i2c_regs[0x37], 0x20);

        let ddm = read_raw_ddm(&mut olt).unwrap();
        assert_eq!(ddm.bias_raw, 0x2401);
        assert_eq!(ddm.temp_raw, 0x0299);
        assert_eq!(ddm.tx_power_raw, 0x0372);
        assert_eq!(ddm.vcc_raw, 0x4020);
    }

    #[test]
    fn gn25l99_calibration_writes_full_128_bytes_without_ux3326_unlock() {
        struct GnMock {
            inner: MockCaneBus,
            i2c_regs: [u8; 256],
            writes: Vec<(u8, u8)>,
        }
        impl CaneBus for GnMock {
            fn read_reg(&mut self, addr: u32) -> io::Result<u32> {
                if addr == REG_I2C_CMD || addr == REG_I2C_ERR {
                    return Ok(0);
                }
                if addr == REG_I2C_RX {
                    let off = (self.inner.read_reg(REG_I2C_OFF)? & 0xff) as usize;
                    return Ok(u32::from(self.i2c_regs[off]));
                }
                self.inner.read_reg(addr)
            }
            fn write_reg(&mut self, addr: u32, val: u32) -> io::Result<()> {
                self.inner.write_reg(addr, val)?;
                if addr == REG_I2C_CMD
                    && val == 1
                    && self.inner.read_reg(REG_I2C_DEV)? == UX3326S_ADDR_WRITE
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

        let mut raw = vec![0u8; CAL_MIN_BLOB_BYTES];
        raw[CAL_CHIP_TYPE_INDEX] = CHIP_TYPE_GN25L99;
        raw[CAL_I2C_ADDR_INDEX] = 0xd0;
        raw[CAL_REG_OFFSET] = 0x0c;
        raw[CAL_REG_OFFSET + 0x38] = 0x53;
        raw[CAL_REG_OFFSET + 0x6a] = 0x21;
        raw[CAL_REG_OFFSET + 0x73] = 0x80;
        let mut xor_sum = 0u8;
        for (i, &b) in raw.iter().enumerate() {
            if i != CAL_CHECKSUM_INDEX {
                xor_sum ^= b;
            }
        }
        raw[CAL_CHECKSUM_INDEX] = xor_sum;

        let (chip_type, i2c_addr, regs) = validate_calibration_blob_full(&raw).unwrap();
        assert_eq!(chip_type, CHIP_TYPE_GN25L99);
        assert_eq!(i2c_addr, 0xd0);
        assert_eq!(regs.len(), GN25L99_REG_COUNT);

        let mut olt = CaneOlt::new(GnMock {
            inner: MockCaneBus::new_ready(),
            i2c_regs: [0; 256],
            writes: Vec::new(),
        });
        let blob = CalibrationBlob {
            source: "test-gn25l99".into(),
            raw,
            chip_type,
            i2c_addr,
            registers: regs,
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
    }
}
