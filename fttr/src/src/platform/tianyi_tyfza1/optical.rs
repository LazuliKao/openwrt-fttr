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

pub const CAL_MIN_BLOB_BYTES: usize = 0x295;
pub const CAL_REG_OFFSET: usize = 0x1c;
pub const CAL_REG_COUNT: usize = 56;
const CAL_CHECKSUM_INDEX: usize = 2;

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
    pub registers: [u8; CAL_REG_COUNT],
    pub is_fallback: bool,
}

static APPLICATION: OnceLock<Mutex<NativeCalibrationApplication>> = OnceLock::new();
static LAST_DDM: OnceLock<Mutex<Option<Ux3326sRawDdm>>> = OnceLock::new();

fn application_state() -> &'static Mutex<NativeCalibrationApplication> {
    APPLICATION.get_or_init(|| Mutex::new(Default::default()))
}

fn ddm_state() -> &'static Mutex<Option<Ux3326sRawDdm>> {
    LAST_DDM.get_or_init(|| Mutex::new(None))
}

/// Validates a `rtkoltbosa_k.bin` / `bosa_olt_calibration` blob and extracts
/// the 56-byte UX3326S register payload (`buf[0x1c..0x54]`).
pub fn validate_calibration_blob(raw: &[u8]) -> io::Result<[u8; CAL_REG_COUNT]> {
    if raw.len() < CAL_MIN_BLOB_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "UX3326S calibration blob too short ({} < {} bytes)",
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
                "UX3326S calibration XOR checksum mismatch (got 0x{xor_sum:02x}, expected 0x{:02x})",
                raw[CAL_CHECKSUM_INDEX]
            ),
        ));
    }
    let mut regs = [0u8; CAL_REG_COUNT];
    regs.copy_from_slice(&raw[CAL_REG_OFFSET..CAL_REG_OFFSET + CAL_REG_COUNT]);
    Ok(regs)
}

pub fn load_factory_calibration() -> io::Result<CalibrationBlob> {
    // 1. Prefer the kernel DTS nvmem cell (`bosa_olt_calibration` @ ubi_factory+0x4800).
    if let Ok(dev) = CaneDevice::open() {
        if let Ok(raw) = dev.read_nvmem_calibration() {
            if let Ok(registers) = validate_calibration_blob(&raw) {
                return Ok(CalibrationBlob {
                    source: "nvmem:bosa_olt_calibration".into(),
                    raw,
                    registers,
                    is_fallback: false,
                });
            }
        }
    }
    // 2. Fall back to operator-placed calibration files.
    for path in CAL_FILE_CANDIDATES {
        if let Ok(raw) = fs::read(path) {
            if let Ok(registers) = validate_calibration_blob(&raw) {
                return Ok(CalibrationBlob {
                    source: (*path).into(),
                    raw,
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
        registers,
        is_fallback: true,
    })
}

pub fn load_calibration_file(path: &Path, offset: u64) -> io::Result<CalibrationBlob> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut raw = Vec::new();
    file.take(CAL_MAX_BYTES_FILE as u64).read_to_end(&mut raw)?;
    let registers = validate_calibration_blob(&raw)?;
    Ok(CalibrationBlob {
        source: path.display().to_string(),
        raw,
        registers,
        is_fallback: false,
    })
}

const CAL_MAX_BYTES_FILE: usize = 4096;

pub fn ux3326s_write_reg<B: CaneBus>(olt: &mut CaneOlt<B>, reg: u8, val: u8) -> io::Result<()> {
    if olt.read_reg(REG_I2C_ERR)? != 0 {
        olt.write_reg(REG_I2C_ERR, 1)?;
    }
    olt.write_reg(REG_I2C_BUS, 0)?;
    olt.write_reg(REG_I2C_DEV, UX3326S_ADDR_WRITE)?;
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
        "UX3326S I2C write reg 0x{reg:02x} error"
    )))
}

pub fn ux3326s_read_reg<B: CaneBus>(olt: &mut CaneOlt<B>, reg: u8) -> io::Result<u8> {
    if olt.read_reg(REG_I2C_ERR)? != 0 {
        olt.write_reg(REG_I2C_ERR, 1)?;
    }
    olt.write_reg(REG_I2C_BUS, 0)?;
    olt.write_reg(REG_I2C_DEV, UX3326S_ADDR_READ)?;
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
        "UX3326S I2C read reg 0x{reg:02x} error"
    )))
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

/// Programs a validated 56-byte calibration register slice into UX3326S page 0.
pub fn program_calibration<B: CaneBus>(
    olt: &mut CaneOlt<B>,
    blob: &CalibrationBlob,
    mut checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<NativeCalibrationApplication> {
    checkpoint()?;
    unlock_ux3326s(olt)?;
    ux3326s_write_reg(olt, 0x7f, 0x00)?;

    for (idx, &byte) in blob.registers.iter().enumerate() {
        checkpoint()?;
        let val = if blob.is_fallback && idx == 0x04 {
            0x00
        } else {
            byte
        };
        ux3326s_write_reg(olt, idx as u8, val)?;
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
        register_writes: CAL_REG_COUNT as u32,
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
            payload_bytes: CAL_REG_COUNT as u32,
            chip_id: Some(0x26),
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
    ux3326s_write_reg(olt, 0x7f, 0x00)?;
    let read_u16 = |olt: &mut CaneOlt<B>, hi_reg: u8, lo_reg: u8| -> io::Result<u16> {
        let hi = ux3326s_read_reg(olt, hi_reg)?;
        let lo = ux3326s_read_reg(olt, lo_reg)?;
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
    let mut evidence = BTreeMap::new();
    // Report raw ADC evidence honestly without fabricating uncalibrated floats.
    match raw {
        Some(ddm) => {
            evidence.insert(
                "temperature_celsius".into(),
                MeasurementEvidence::unavailable(
                    "UX3326S FPGA-I2C",
                    "C",
                    format!("uncalibrated_adc_raw=0x{:04x}", ddm.temp_raw),
                ),
            );
            evidence.insert(
                "vcc_voltage".into(),
                MeasurementEvidence::unavailable(
                    "UX3326S FPGA-I2C",
                    "V",
                    format!("uncalibrated_adc_raw=0x{:04x}", ddm.vcc_raw),
                ),
            );
            evidence.insert(
                "laser_bias_current_ma".into(),
                MeasurementEvidence::unavailable(
                    "UX3326S FPGA-I2C",
                    "mA",
                    format!("uncalibrated_adc_raw=0x{:04x}", ddm.bias_raw),
                ),
            );
            evidence.insert(
                "tx_power_dbm".into(),
                MeasurementEvidence::unavailable(
                    "UX3326S FPGA-I2C",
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
                        "UX3326S FPGA-I2C",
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
            registers: UX3326S_DEFAULT_CAL,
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
}
