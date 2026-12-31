// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Shared UX3326 factory calibration, DDM and temperature compensation.
#![allow(dead_code)]

use std::{
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "platform-zte-zx279201")]
pub use fttr_core::zte_offline::{ux3326_bus, UX3326_ADDR};
pub const UX3326_REG_CHIP_ID: u8 = fttr_core::zte_calibration::UX3326_CHIP_ID_OFFSET as u8;
pub const UX3326_CHIP_ID: u8 = fttr_core::zte_calibration::UX3326_EXPECTED_CHIP_ID;
pub const UX3326_INIT_LEN: usize = fttr_core::zte_calibration::UX3326_INIT_LEN;
pub const UX3326_REG_DDM_START: u8 = 0x2e;
pub const UX3326_DDM_LEN: usize = 8;

/// Per-byte write settling delay (10 ms).
const UX3326_WRITE_DELAY: Duration = Duration::from_millis(10);
const UX3326_INIT_RETRY_BACKOFF: Duration = Duration::from_secs(15);
const DDM_CACHE_TTL: Duration = Duration::from_secs(2);
const DDM_SOURCE_FACTORY: &str = "FTTR UX3326 @0x60 (per-unit bob_ux3326.bin coefficients)";

const DDM_FIELDS: [(&str, &str); 4] = [
    ("temperature_celsius", "C"),
    ("vcc_voltage", "V"),
    ("laser_bias_current_ma", "mA"),
    ("tx_power_dbm", "dBm"),
];

use fttr_core::ux3326_temp_comp::{
    sync_code_pair, temp_index_84, CodePairIo, CompensatorSchedule, SyncOutcome,
};
pub use fttr_core::zte_calibration::{
    ieee_crc32, DdmCoefficients, FactoryRecord, TempCompChannel, TempCompTable, UX3326_CAL_CRC_LEN,
    UX3326_CAL_DEFAULT_LEN, UX3326_CAL_PAYLOAD_LEN, UX3326_CAL_RAW_LEN,
};

/// Read-only view of a `bob_ux3326.bin` calibration record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ux3326CalFormat {
    /// Pre-conversion 832-byte raw record.
    Raw832,
    /// Unchecked 1336-byte default table without trailing CRC.
    Default1336,
    /// Runtime 1344-byte record with trailing little-endian IEEE CRC-32.
    Runtime1344 { crc_stored: u32, crc_calc: u32 },
}

impl Ux3326CalFormat {
    pub fn crc_valid(self) -> Option<bool> {
        match self {
            Self::Runtime1344 {
                crc_stored,
                crc_calc,
            } => Some(crc_stored == crc_calc),
            Self::Raw832 | Self::Default1336 => None,
        }
    }
}

/// Read a `bob_ux3326.bin` buffer in read-only mode without modifying it.
pub fn parse_calibration(data: &[u8]) -> io::Result<Ux3326CalFormat> {
    match data.len() {
        UX3326_CAL_RAW_LEN => Ok(Ux3326CalFormat::Raw832),
        UX3326_CAL_DEFAULT_LEN => Ok(Ux3326CalFormat::Default1336),
        UX3326_CAL_CRC_LEN => {
            let crc_calc = ieee_crc32(&data[..UX3326_CAL_PAYLOAD_LEN]);
            let crc_stored = u32::from_le_bytes([
                data[UX3326_CAL_PAYLOAD_LEN],
                data[UX3326_CAL_PAYLOAD_LEN + 1],
                data[UX3326_CAL_PAYLOAD_LEN + 2],
                data[UX3326_CAL_PAYLOAD_LEN + 3],
            ]);
            Ok(Ux3326CalFormat::Runtime1344 {
                crc_stored,
                crc_calc,
            })
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected UX3326 calibration size: {other}"),
        )),
    }
}

/// Inspect a calibration file strictly read-only.
pub fn inspect_calibration_file(path: &Path) -> io::Result<Ux3326CalFormat> {
    let data = std::fs::read(path)?;
    parse_calibration(&data)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InitOutcome {
    AlreadyMatched,
    Programmed { writes: u32 },
}

fn last_init_failure() -> &'static Mutex<Option<(Instant, String)>> {
    static LAST_FAIL: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
    LAST_FAIL.get_or_init(|| Mutex::new(None))
}

fn init_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn application_state() -> &'static Mutex<fttr_api::NativeCalibrationApplication> {
    static APP: OnceLock<Mutex<fttr_api::NativeCalibrationApplication>> = OnceLock::new();
    APP.get_or_init(|| Mutex::new(fttr_api::NativeCalibrationApplication::default()))
}

fn factory_record() -> &'static Result<FactoryRecord, fttr_api::NativeCalibrationTable> {
    static RECORD: OnceLock<Result<FactoryRecord, fttr_api::NativeCalibrationTable>> =
        OnceLock::new();
    RECORD.get_or_init(fttr_core::zte_calibration::load_factory_record)
}

static INIT_GENERATION: AtomicU64 = AtomicU64::new(0);
static LIVE_SIGNATURE_VERIFIED: AtomicBool = AtomicBool::new(false);

fn init_generation() -> u64 {
    INIT_GENERATION.load(Ordering::Acquire)
}

#[inline]
pub(crate) fn is_live_signature_verified() -> bool {
    LIVE_SIGNATURE_VERIFIED.load(Ordering::Acquire)
}

fn i2c_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn active_temp_comp_table() -> Option<&'static TempCompTable> {
    static TABLE: OnceLock<Option<TempCompTable>> = OnceLock::new();
    TABLE
        .get_or_init(|| factory_record().as_ref().ok()?.temp_comp_table())
        .as_ref()
}

fn temp_comp_channels_template(
    table: Option<&TempCompTable>,
    index: Option<u8>,
) -> Vec<fttr_api::TemperatureCompensationChannel> {
    TempCompChannel::ALL
        .into_iter()
        .map(|channel| {
            let enabled = table.is_some_and(|t| t.is_enabled(channel));
            let target_code = if enabled {
                table
                    .zip(index)
                    .and_then(|(t, i)| t.target_code(channel, i))
            } else {
                None
            };
            fttr_api::TemperatureCompensationChannel {
                channel: channel.name().into(),
                enabled,
                reg_base: channel.reg_base(),
                target_code,
                current_code: None,
                in_sync: None,
                last_write_unix: None,
                error: None,
            }
        })
        .collect()
}

fn default_temp_comp_status() -> fttr_api::TemperatureCompensationStatus {
    let record = factory_record().as_ref().ok();
    let table = active_temp_comp_table();
    let (enabled, reason) = match (record, table) {
        (None, _) | (_, None) => (false, "no_valid_factory_table"),
        (_, Some(t)) if !t.any_enabled() => (false, "table_disabled"),
        _ => (false, "awaiting_first_check"),
    };
    fttr_api::TemperatureCompensationStatus {
        enabled,
        reason: reason.into(),
        calibration_sha256: record.and_then(|r| r.table.sha256.clone()),
        raw_temperature: None,
        table_index: None,
        target_code: None,
        last_check_unix: None,
        last_write_unix: None,
        error: None,
        channels: Some(temp_comp_channels_template(table, None)),
    }
}

fn temp_comp_status_slot() -> &'static Mutex<fttr_api::TemperatureCompensationStatus> {
    static STATUS: OnceLock<Mutex<fttr_api::TemperatureCompensationStatus>> = OnceLock::new();
    STATUS.get_or_init(|| Mutex::new(default_temp_comp_status()))
}

/// Snapshot of the live UX3326 temperature-compensation state for ubus `get_status`.
pub(crate) fn temp_comp_status() -> fttr_api::TemperatureCompensationStatus {
    temp_comp_status_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn active_ddm_coefficients() -> Result<(DdmCoefficients, &'static str), String> {
    match factory_record() {
        Ok(record) => record
            .ddm_coefficients()
            .map(|coeffs| (coeffs, DDM_SOURCE_FACTORY))
            .ok_or_else(|| "invalid_ddm_coefficients".to_owned()),
        Err(table) => Err(table
            .error
            .clone()
            .unwrap_or_else(|| "calibration_unavailable".to_owned())),
    }
}

fn now_unix() -> Option<u32> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    u32::try_from(secs).ok()
}

/// Apply the 40-byte `0x00..=0x27` UX3326 init block:
/// - rejects invalid target chip ID (`reg 0x27 != 0x55`)
/// - rejects unresponsive bus (`0xff` readback)
/// - skips writes if live registers already match byte-for-byte
/// - writes `0x00..=0x27` in ascending order (`0x27 = 0x55` last)
/// - verifies full 40-byte readback after programming
pub(crate) fn apply_init_block(
    init_bytes: &[u8; UX3326_INIT_LEN],
    mut read_block: impl FnMut(&mut [u8; UX3326_INIT_LEN]) -> io::Result<()>,
    mut write_byte: impl FnMut(u8, u8) -> io::Result<()>,
    mut sleep_byte: impl FnMut(),
) -> io::Result<InitOutcome> {
    if init_bytes[UX3326_REG_CHIP_ID as usize] != UX3326_CHIP_ID {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "refusing UX3326 init with unexpected chip_id {:#04x} (expected {UX3326_CHIP_ID:#04x})",
                init_bytes[UX3326_REG_CHIP_ID as usize]
            ),
        ));
    }

    let mut current = [0u8; UX3326_INIT_LEN];
    read_block(&mut current)?;
    if current[0] == 0xff || current.iter().all(|&b| b == 0xff) {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "FTTR UX3326 @0x60 not responding (read 0xff)",
        ));
    }
    if current == *init_bytes {
        return Ok(InitOutcome::AlreadyMatched);
    }

    for (reg, &val) in init_bytes.iter().enumerate() {
        write_byte(reg as u8, val)?;
        sleep_byte();
    }

    let mut verify = [0u8; UX3326_INIT_LEN];
    read_block(&mut verify)?;
    if let Some(idx) = (0..UX3326_INIT_LEN).find(|&i| verify[i] != init_bytes[i]) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "UX3326 readback mismatch at reg {idx:#04x}: wrote {:#04x}, read {:#04x}",
                init_bytes[idx], verify[idx]
            ),
        ));
    }

    Ok(InitOutcome::Programmed {
        writes: UX3326_INIT_LEN as u32,
    })
}

fn read_chip_id() -> io::Result<u8> {
    let mut chip_id = [0u8; 1];
    read_regs(UX3326_REG_CHIP_ID, &mut chip_id)?;
    Ok(chip_id[0])
}

/// Ensure UX3326 holds the validated per-unit `bob_ux3326.bin` `0x00..=0x27` block.
///
/// - Returns `Ok(true)` when the factory block is verified live (either already
///   matching or newly programmed and read back).
/// - On boards permitting the legacy fallback, returns `Ok(false)` when no valid
///   factory table exists in MTD, but the live
///   chip already reports signature `0x27 == 0x55` (never mutates hardware).
/// - Returns `Err` when programming/verification fails or the chip is uninitialized
///   without a valid factory table.
pub fn ensure_initialized_from_factory() -> io::Result<bool> {
    #[cfg(feature = "platform-zte-zx279201")]
    let legacy_calibration = fttr_core::platform::zx279201::Board::detect()
        .map_err(io::Error::other)?
        .spec()
        .optics
        .allow_legacy_calibration;
    #[cfg(not(feature = "platform-zte-zx279201"))]
    let legacy_calibration = false;
    let _guard = init_lock().lock().unwrap_or_else(|e| e.into_inner());
    let prev = application();
    if prev.applied && prev.live_signature_verified && read_chip_id().ok() == Some(UX3326_CHIP_ID) {
        return Ok(true);
    }
    if let Some((at, ref msg)) = *last_init_failure()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
    {
        if at.elapsed() < UX3326_INIT_RETRY_BACKOFF {
            return Err(io::Error::other(msg.clone()));
        }
    }

    let record = match factory_record() {
        Ok(record) => record,
        Err(table) => {
            let err_msg = table
                .error
                .clone()
                .unwrap_or_else(|| "no valid bob_ux3326.bin in MTD".into());
            let live_ok = read_chip_id().ok() == Some(UX3326_CHIP_ID);
            if let Ok(mut slot) = application_state().lock() {
                *slot = fttr_api::NativeCalibrationApplication {
                    applied: false,
                    applied_unix: None,
                    sha256: table.sha256.clone(),
                    register_writes: 0,
                    live_signature_verified: live_ok,
                    error: Some(err_msg.clone()),
                };
            }
            LIVE_SIGNATURE_VERIFIED.store(live_ok, Ordering::Release);
            if live_ok && legacy_calibration {
                *last_init_failure()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                return Ok(false);
            }
            *last_init_failure()
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), err_msg.clone()));
            return Err(io::Error::new(io::ErrorKind::NotFound, err_msg));
        }
    };

    // A cold UX3326 powers up with reg 0x27 != 0x55; the 0x55 signature is
    // written as the last byte of the validated 0x00..=0x27 factory block.
    // `apply_init_block` still rejects unresponsive all-0xff reads, validates
    // the target table's 0x27 == 0x55 signature, and verifies full readback.
    // Keep `legacy_calibration` strictly for the missing-MTD fallback above.
    let res = apply_init_block(
        record.init_block(),
        |buf| read_regs(0x00, buf),
        |reg, val| write_reg(reg, val),
        || thread::sleep(UX3326_WRITE_DELAY),
    );
    invalidate_ddm_cache();

    match res {
        Ok(outcome) => {
            let writes = match outcome {
                InitOutcome::AlreadyMatched => {
                    eprintln!(
                        "zte-zx279201: UX3326 already matches {} (sha256={})",
                        record.table.source,
                        record.table.sha256.as_deref().unwrap_or("unknown")
                    );
                    0
                }
                InitOutcome::Programmed { writes } => {
                    eprintln!(
                        "zte-zx279201: UX3326 initialized {writes} bytes (0x00..0x27) from {} (sha256={})",
                        record.table.source,
                        record.table.sha256.as_deref().unwrap_or("unknown")
                    );
                    writes
                }
            };
            if let Ok(mut slot) = application_state().lock() {
                *slot = fttr_api::NativeCalibrationApplication {
                    applied: true,
                    applied_unix: now_unix(),
                    sha256: record.table.sha256.clone(),
                    register_writes: writes,
                    live_signature_verified: true,
                    error: None,
                };
            }
            LIVE_SIGNATURE_VERIFIED.store(true, Ordering::Release);
            INIT_GENERATION.fetch_add(1, Ordering::Release);
            *last_init_failure()
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            Ok(true)
        }
        Err(err) => {
            if let Ok(mut slot) = application_state().lock() {
                *slot = fttr_api::NativeCalibrationApplication {
                    applied: false,
                    applied_unix: None,
                    sha256: record.table.sha256.clone(),
                    register_writes: 0,
                    live_signature_verified: false,
                    error: Some(err.to_string()),
                };
            }
            LIVE_SIGNATURE_VERIFIED.store(false, Ordering::Release);
            *last_init_failure()
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), err.to_string()));
            Err(err)
        }
    }
}

/// Current UX3326 calibration application receipt.
pub fn application() -> fttr_api::NativeCalibrationApplication {
    application_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Cached read-only factory calibration metadata from JFFS2 partitions
/// (`parameter tags` / `usercfg`). Never mutates flash partitions.
pub fn info() -> fttr_api::NativeCalibrationInfo {
    let factory_table = match factory_record() {
        Ok(record) => record.table.clone(),
        Err(table) => table.clone(),
    };
    fttr_api::NativeCalibrationInfo {
        profile: fttr_core::zte_calibration::calibration_profile(),
        factory_table,
        application: application(),
        can_apply: false,
        can_upload: false,
        can_select: false,
    }
}

#[derive(Clone)]
struct DdmCache {
    at: Instant,
    raw_temp_word: Option<u16>,
    values: [Option<f32>; 4],
    measurements: fttr_api::Measurements,
}

fn ddm_cache() -> &'static Mutex<Option<DdmCache>> {
    static CACHE: OnceLock<Mutex<Option<DdmCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cached_raw_temp_word() -> Option<u16> {
    let slot = ddm_cache().lock().ok()?;
    let cached = slot.as_ref()?;
    (cached.at.elapsed() < DDM_CACHE_TTL)
        .then_some(cached.raw_temp_word)
        .flatten()
}

/// Drop cached DDM readings immediately after a laser state or LUT register transition.
pub(crate) fn invalidate_ddm_cache() {
    if let Ok(mut slot) = ddm_cache().lock() {
        *slot = None;
    }
}

#[cfg(feature = "platform-zte-zx279201-zwrt")]
pub(crate) fn invalidate_live_calibration() {
    let _guard = init_lock().lock().unwrap_or_else(|e| e.into_inner());
    LIVE_SIGNATURE_VERIFIED.store(false, Ordering::Release);
    if let Ok(mut app) = application_state().lock() {
        *app = fttr_api::NativeCalibrationApplication::default();
    }
    INIT_GENERATION.fetch_add(1, Ordering::Release);
    invalidate_ddm_cache();
}

fn unavailable_ddm(
    source: &str,
    reason: &str,
) -> (Option<u16>, [Option<f32>; 4], fttr_api::Measurements) {
    let mut measurements = fttr_api::Measurements::new();
    for (field, unit) in DDM_FIELDS {
        measurements.insert(
            field.into(),
            fttr_api::MeasurementEvidence::unavailable(source, unit, reason),
        );
    }
    (None, [None, None, None, None], measurements)
}

fn push_ddm_field(
    measurements: &mut fttr_api::Measurements,
    source: &str,
    field: &str,
    unit: &str,
    adc: u16,
    value: Option<f32>,
    unavailable_reason: &str,
) -> Option<f32> {
    if let Some(v) = value.filter(|v| v.is_finite()) {
        measurements.insert(
            field.into(),
            fttr_api::MeasurementEvidence::observed(source, unit, format!("{adc:#06x}")),
        );
        Some(v)
    } else {
        measurements.insert(
            field.into(),
            fttr_api::MeasurementEvidence::unavailable(source, unit, unavailable_reason),
        );
        None
    }
}

/// Convert big-endian UX3326 ADC words `[temp, volt, bias, tx_power]` using
/// explicit linear scaling coefficients (truncate to 16-bit integer before fixed-point scaling).
pub fn decode_ddm_words_with(
    words: [u16; 4],
    coeffs: &DdmCoefficients,
    source: &str,
) -> ([Option<f32>; 4], fttr_api::Measurements) {
    let mut measurements = fttr_api::Measurements::new();

    let temp_raw = (f64::from(words[0]) * coeffs.temp.0 + coeffs.temp.1)
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
    let temp = f32::from(temp_raw) / 256.0;

    let volt_raw = (f64::from(words[1]) * coeffs.volt.0 + coeffs.volt.1)
        .clamp(0.0, f64::from(u16::MAX)) as u16;
    let volt = f32::from(volt_raw) / 10_000.0;

    let bias_raw = (f64::from(words[2]) * coeffs.bias.0 + coeffs.bias.1)
        .clamp(0.0, f64::from(u16::MAX)) as u16;
    let bias = f32::from(bias_raw) / 500.0;

    let tx_raw = (f64::from(words[3]) * coeffs.tx_power.0 + coeffs.tx_power.1)
        .clamp(0.0, f64::from(u16::MAX)) as u16;
    let (tx_power, tx_reason) = if tx_raw == 0 {
        (None, "laser_off")
    } else {
        let mw = f64::from(tx_raw) / 10_000.0;
        if mw.is_finite() && mw > 0.0 {
            let dbm = (10.0 * mw.log10()) as f32;
            (Some(dbm), "non_finite")
        } else {
            (None, "invalid_tx_power")
        }
    };

    let values = [
        push_ddm_field(
            &mut measurements,
            source,
            DDM_FIELDS[0].0,
            DDM_FIELDS[0].1,
            words[0],
            Some(temp),
            "non_finite",
        ),
        push_ddm_field(
            &mut measurements,
            source,
            DDM_FIELDS[1].0,
            DDM_FIELDS[1].1,
            words[1],
            Some(volt),
            "non_finite",
        ),
        push_ddm_field(
            &mut measurements,
            source,
            DDM_FIELDS[2].0,
            DDM_FIELDS[2].1,
            words[2],
            Some(bias),
            "non_finite",
        ),
        push_ddm_field(
            &mut measurements,
            source,
            DDM_FIELDS[3].0,
            DDM_FIELDS[3].1,
            words[3],
            tx_power,
            tx_reason,
        ),
    ];
    (values, measurements)
}

/// Convert big-endian UX3326 ADC words `[temp, volt, bias, tx_power]` using the
/// active per-unit `bob_ux3326.bin` coefficients.
pub fn decode_ddm_words(words: [u16; 4]) -> ([Option<f32>; 4], fttr_api::Measurements) {
    let (coeffs, source) = match active_ddm_coefficients() {
        Ok(pair) => pair,
        Err(reason) => {
            let (_, values, measurements) = unavailable_ddm(DDM_SOURCE_FACTORY, &reason);
            return (values, measurements);
        }
    };
    decode_ddm_words_with(words, &coeffs, source)
}

fn read_ddm_uncached() -> (Option<u16>, [Option<f32>; 4], fttr_api::Measurements) {
    let (coeffs, source) = match active_ddm_coefficients() {
        Ok(pair) => pair,
        Err(reason) => return unavailable_ddm(DDM_SOURCE_FACTORY, &reason),
    };
    let mut chip_id = [0u8; 1];
    if let Err(err) = read_regs(UX3326_REG_CHIP_ID, &mut chip_id) {
        return unavailable_ddm(source, &format!("i2c_read_failed: {err}"));
    }
    if chip_id[0] != UX3326_CHIP_ID {
        return unavailable_ddm(
            source,
            &format!(
                "unexpected_chip_id: {:#04x} (expected {UX3326_CHIP_ID:#04x})",
                chip_id[0]
            ),
        );
    }
    let mut raw = [0u8; UX3326_DDM_LEN];
    if let Err(err) = read_regs(UX3326_REG_DDM_START, &mut raw) {
        return unavailable_ddm(source, &format!("i2c_read_failed: {err}"));
    }
    let words = [
        u16::from_be_bytes([raw[0], raw[1]]),
        u16::from_be_bytes([raw[2], raw[3]]),
        u16::from_be_bytes([raw[4], raw[5]]),
        u16::from_be_bytes([raw[6], raw[7]]),
    ];
    let (values, measurements) = decode_ddm_words_with(words, &coeffs, source);
    (Some(words[0]), values, measurements)
}

/// Read-only transceiver DDM evidence snapshot backed by a short-TTL cache.
/// Verifies UX3326 chip ID `0x27 == 0x55` before reading `0x2e..0x35`.
pub fn snapshot_ddm_evidence() -> ([Option<f32>; 4], fttr_api::Measurements) {
    let mut slot = ddm_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = slot.as_ref() {
        let age = cached.at.elapsed();
        if age < DDM_CACHE_TTL {
            let mut evidence = cached.measurements.clone();
            let age_secs = age.as_secs();
            for item in evidence.values_mut() {
                if item.raw.is_some() {
                    item.age_seconds = Some(age_secs);
                }
            }
            return (cached.values, evidence);
        }
    }
    let (raw_temp_word, values, mut measurements) = read_ddm_uncached();
    for item in measurements.values_mut() {
        if item.raw.is_some() {
            item.age_seconds = Some(0);
        }
    }
    *slot = Some(DdmCache {
        at: Instant::now(),
        raw_temp_word,
        values,
        measurements: measurements.clone(),
    });
    (values, measurements)
}

fn read_verified_temp_word() -> io::Result<u16> {
    if let Some(word) = cached_raw_temp_word() {
        return Ok(word);
    }
    let chip_id = read_chip_id()?;
    if chip_id != UX3326_CHIP_ID {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            format!("unexpected UX3326 chip_id {chip_id:#04x} (expected {UX3326_CHIP_ID:#04x})"),
        ));
    }
    let mut raw = [0u8; 2];
    read_regs(UX3326_REG_DDM_START, &mut raw)?;
    Ok(u16::from_be_bytes(raw))
}

fn temp_celsius_from_raw(raw_temp_word: u16, coeffs: &DdmCoefficients) -> i32 {
    let temp_q8_8 = (f64::from(raw_temp_word) * coeffs.temp.0 + coeffs.temp.1)
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
    // Signed truncating division toward zero.
    i32::from(temp_q8_8 / 256)
}

/// Low-overhead UX3326 4-channel temperature compensator (`bias`/`mod`/`apd`/`apc`),
/// running on the existing runtime thread with a 60 s cadence and DDM-cache reuse.
#[derive(Debug, Default)]
pub(crate) struct TempComp {
    schedule: CompensatorSchedule,
    observed_gen: Option<u64>,
    last_temp_index: Option<u8>,
    needs_first_check: bool,
}

impl TempComp {
    pub(crate) fn reset(&mut self) {
        self.schedule.reset();
        self.last_temp_index = None;
        self.needs_first_check = true;
    }

    pub(crate) fn poll(&mut self, now: Instant, allowed: bool) -> io::Result<()> {
        if !allowed {
            let was_active = self.last_temp_index.is_some() || self.observed_gen.is_some();
            self.reset();
            if was_active {
                if let Ok(mut slot) = temp_comp_status_slot().lock() {
                    slot.enabled = false;
                    if slot.error.is_none() {
                        slot.reason = "owner_not_enabled".into();
                    }
                }
            }
            return Ok(());
        }
        let Some(table) = active_temp_comp_table() else {
            return Ok(());
        };
        if !table.any_enabled() {
            return Ok(());
        }
        let Ok(record) = factory_record() else {
            return Ok(());
        };
        let Some(coeffs) = record.ddm_coefficients() else {
            return Ok(());
        };
        struct RealPairIo;
        impl CodePairIo for RealPairIo {
            fn read_reg(&mut self, reg: u8) -> io::Result<u8> {
                let mut buf = [0u8; 1];
                read_regs(reg, &mut buf)?;
                Ok(buf[0])
            }
            fn write_reg(&mut self, reg: u8, value: u8) -> io::Result<()> {
                write_reg(reg, value)?;
                thread::sleep(UX3326_WRITE_DELAY);
                Ok(())
            }
        }
        let result = self.poll_with(
            now,
            true,
            init_generation(),
            table,
            &coeffs,
            read_verified_temp_word,
            &mut RealPairIo,
            invalidate_ddm_cache,
        );
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_with(
        &mut self,
        now: Instant,
        allowed: bool,
        generation: u64,
        table: &TempCompTable,
        coeffs: &DdmCoefficients,
        mut read_temp_word: impl FnMut() -> io::Result<u16>,
        pair_io: &mut impl CodePairIo,
        mut invalidate_cache: impl FnMut(),
    ) -> io::Result<()> {
        if !allowed {
            self.reset();
            return Ok(());
        }
        if !table.any_enabled() {
            return Ok(());
        }
        if self.observed_gen != Some(generation) {
            self.observed_gen = Some(generation);
            self.reset();
        }
        let immediate = self.needs_first_check;
        if !self.schedule.claim(now, immediate) {
            return Ok(());
        }
        self.needs_first_check = false;

        let timestamp = now_unix();
        let raw_temp = match read_temp_word() {
            Ok(raw) => raw,
            Err(err) => {
                if let Ok(mut slot) = temp_comp_status_slot().lock() {
                    slot.enabled = false;
                    slot.reason = "adc_read_failed".into();
                    slot.last_check_unix = timestamp;
                    slot.error = Some(err.to_string());
                }
                return Err(err);
            }
        };
        let temp_c = temp_celsius_from_raw(raw_temp, coeffs);
        let idx = temp_index_84(temp_c, true).expect("clamped index 0..=83");
        if self.last_temp_index == Some(idx) {
            if let Ok(mut slot) = temp_comp_status_slot().lock() {
                slot.enabled = true;
                slot.reason = "unchanged".into();
                slot.raw_temperature = Some(raw_temp);
                slot.table_index = Some(idx);
                slot.last_check_unix = timestamp;
                slot.error = None;
            }
            return Ok(());
        }

        let mut any_updated = false;
        let mut updates = [None::<(&'static str, u16)>; 4];
        let mut channel_states = temp_comp_channels_template(Some(table), Some(idx));
        let prev_write_times: [Option<u32>; 4] = temp_comp_status_slot()
            .lock()
            .ok()
            .and_then(|slot| {
                let list = slot.channels.as_ref()?;
                let mut out = [None; 4];
                for ch in TempCompChannel::ALL {
                    out[ch.index()] = list
                        .iter()
                        .find(|entry| entry.channel == ch.name())
                        .and_then(|entry| entry.last_write_unix);
                }
                Some(out)
            })
            .unwrap_or([None; 4]);
        for (i, ts) in prev_write_times.into_iter().enumerate() {
            channel_states[i].last_write_unix = ts;
        }

        for channel in TempCompChannel::ALL {
            let Some(code) = table.target_code(channel, idx) else {
                continue;
            };
            let entry = &mut channel_states[channel.index()];
            match sync_code_pair(channel.reg_base(), code, pair_io) {
                Ok(SyncOutcome::Unchanged) => {
                    entry.current_code = Some(code);
                    entry.in_sync = Some(true);
                }
                Ok(SyncOutcome::Updated) => {
                    any_updated = true;
                    entry.current_code = Some(code);
                    entry.in_sync = Some(true);
                    entry.last_write_unix = timestamp;
                    updates[channel.index()] = Some((channel.name(), code));
                }
                Err(err) => {
                    let msg = err.to_string();
                    entry.in_sync = Some(false);
                    entry.error = Some(msg.clone());
                    if any_updated {
                        invalidate_cache();
                    }
                    if let Ok(mut slot) = temp_comp_status_slot().lock() {
                        slot.enabled = false;
                        slot.reason = "write_failed".into();
                        slot.raw_temperature = Some(raw_temp);
                        slot.table_index = Some(idx);
                        slot.last_check_unix = timestamp;
                        if any_updated {
                            slot.last_write_unix = timestamp;
                        }
                        slot.error = Some(msg);
                        slot.channels = Some(channel_states);
                    }
                    // Do not advance last_temp_index unless every enabled channel succeeded.
                    return Err(err.into_io_error());
                }
            }
        }

        if any_updated {
            invalidate_cache();
            let mut summary = String::new();
            for (name, code) in updates.into_iter().flatten() {
                if !summary.is_empty() {
                    summary.push(' ');
                }
                use std::fmt::Write;
                let _ = write!(&mut summary, "{name}={code}");
            }
            println!("zte-zx279201: UX3326 temp comp idx={idx} ({temp_c}C) updated {summary}");
        }
        if let Ok(mut slot) = temp_comp_status_slot().lock() {
            slot.enabled = true;
            slot.reason = if any_updated { "updated" } else { "unchanged" }.into();
            slot.raw_temperature = Some(raw_temp);
            slot.table_index = Some(idx);
            slot.last_check_unix = timestamp;
            if any_updated {
                slot.last_write_unix = timestamp;
            }
            slot.error = None;
            slot.channels = Some(channel_states);
        }
        self.last_temp_index = Some(idx);
        Ok(())
    }
}

/// Read consecutive bytes from the board's downlink UX3326.
pub fn read_regs(reg: u8, buf: &mut [u8]) -> io::Result<()> {
    let _guard = i2c_lock().lock().unwrap_or_else(|e| e.into_inner());
    let endpoint = optical_endpoint()?;
    read_regs_at(&endpoint.bus, endpoint.address, reg, buf)
}

/// Write a single byte register to the board's downlink UX3326.
pub fn write_reg(reg: u8, value: u8) -> io::Result<()> {
    let _guard = i2c_lock().lock().unwrap_or_else(|e| e.into_inner());
    let endpoint = optical_endpoint()?;
    write_reg_at(&endpoint.bus, endpoint.address, reg, value)
}

#[cfg(feature = "platform-zte-zx279201")]
use fttr_core::platform::zx279201::optical_endpoint;
#[cfg(not(feature = "platform-zte-zx279201"))]
use fttr_core::platform::zx279201::zwrt_optical_endpoint as optical_endpoint;

pub use fttr_core::zte_offline::{
    ux3326_read_regs_at as read_regs_at, ux3326_write_reg_at as write_reg_at,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ieee_crc32_matches_standard_vector() {
        assert_eq!(ieee_crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn parse_calibration_handles_supported_layouts() {
        let raw = vec![0xaa; UX3326_CAL_RAW_LEN];
        assert_eq!(parse_calibration(&raw).unwrap(), Ux3326CalFormat::Raw832);

        let def = vec![0x55; UX3326_CAL_DEFAULT_LEN];
        assert_eq!(
            parse_calibration(&def).unwrap(),
            Ux3326CalFormat::Default1336
        );

        let mut rt = vec![0x11; UX3326_CAL_CRC_LEN];
        let crc = ieee_crc32(&rt[..UX3326_CAL_PAYLOAD_LEN]);
        rt[UX3326_CAL_PAYLOAD_LEN..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(parse_calibration(&rt).unwrap().crc_valid(), Some(true));

        rt[UX3326_CAL_CRC_LEN - 1] ^= 0xff;
        assert_eq!(parse_calibration(&rt).unwrap().crc_valid(), Some(false));

        assert!(parse_calibration(&[0u8; 16]).is_err());
    }

    #[test]
    fn apply_init_block_skips_matching_programs_in_order_and_rejects_bad_states() {
        let mut target = [0u8; UX3326_INIT_LEN];
        target[0] = 0x02;
        target[8] = 0x20;
        target[UX3326_REG_CHIP_ID as usize] = UX3326_CHIP_ID;

        // Already matching: zero writes.
        let mut writes = Vec::new();
        let outcome = apply_init_block(
            &target,
            |buf| {
                buf.copy_from_slice(&target);
                Ok(())
            },
            |reg, val| {
                writes.push((reg, val));
                Ok(())
            },
            || {},
        )
        .unwrap();
        assert_eq!(outcome, InitOutcome::AlreadyMatched);
        assert!(writes.is_empty());

        // Cold POR state (reg 0x08=0, reg 0x27=0): writes 0x00..=0x27 in order and verifies.
        let live = std::cell::RefCell::new([0u8; UX3326_INIT_LEN]);
        live.borrow_mut()[1] = 0x80;
        let mut writes = Vec::new();
        let mut sleeps = 0u32;
        let outcome = apply_init_block(
            &target,
            |buf| {
                buf.copy_from_slice(&*live.borrow());
                Ok(())
            },
            |reg, val| {
                writes.push((reg, val));
                live.borrow_mut()[reg as usize] = val;
                Ok(())
            },
            || sleeps += 1,
        )
        .unwrap();
        assert_eq!(
            outcome,
            InitOutcome::Programmed {
                writes: UX3326_INIT_LEN as u32
            }
        );
        assert_eq!(writes.len(), UX3326_INIT_LEN);
        assert_eq!(writes.first().copied(), Some((0x00, 0x02)));
        assert_eq!(writes.last().copied(), Some((0x27, 0x55)));
        assert_eq!(sleeps, UX3326_INIT_LEN as u32);

        // Unresponsive 0xff readback: fails without writing.
        let mut writes = Vec::new();
        let err = apply_init_block(
            &target,
            |buf| {
                buf.fill(0xff);
                Ok(())
            },
            |reg, val| {
                writes.push((reg, val));
                Ok(())
            },
            || {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        assert!(writes.is_empty());

        // Readback mismatch after programming: fails clearly.
        let stuck = std::cell::RefCell::new([0u8; UX3326_INIT_LEN]);
        let err = apply_init_block(
            &target,
            |buf| {
                buf.copy_from_slice(&*stuck.borrow());
                Ok(())
            },
            |reg, val| {
                if reg != 0x08 {
                    stuck.borrow_mut()[reg as usize] = val;
                }
                Ok(())
            },
            || {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("0x08"));

        // Wrong chip_id in target table: refuses before touching I2C.
        let mut bad_target = target;
        bad_target[UX3326_REG_CHIP_ID as usize] = 0x00;
        let err = apply_init_block(
            &bad_target,
            |_| unreachable!(),
            |_, _| unreachable!(),
            || {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn decode_ddm_words_matches_synthetic_vectors() {
        // Synthetic custom coefficients covering integer truncation and negative dBm.
        let custom = DdmCoefficients {
            bias: (1.5, 100.0),
            temp: (1.25, -16_000.0),
            volt: (0.8, 250.0),
            tx_power: (0.5, 50.0),
        };
        let (values, evidence) = decode_ddm_words_with(
            [0x5000, 0x9000, 0x2000, 0x1000],
            &custom,
            DDM_SOURCE_FACTORY,
        );
        let temp = values[0].unwrap();
        let volt = values[1].unwrap();
        let bias = values[2].unwrap();
        let tx = values[3].unwrap();
        assert!((temp - 37.5).abs() < 0.01, "temp={temp}");
        assert!((volt - 2.9741).abs() < 0.001, "volt={volt}");
        assert!((bias - 24.776).abs() < 0.01, "bias={bias}");
        assert!((tx - (-6.782)).abs() < 0.01, "tx={tx}");
        for (field, _) in DDM_FIELDS {
            let entry = &evidence[field];
            assert!(
                entry.raw.is_some() && entry.reason.is_none(),
                "{field} should be observed: {entry:?}"
            );
            assert!(entry.source.contains("bob_ux3326.bin"));
        }
        assert_eq!(evidence["tx_power_dbm"].raw.as_deref(), Some("0x1000"));
    }

    #[test]
    fn decode_ddm_words_marks_laser_off_tx_power_unavailable() {
        let coeffs = DdmCoefficients {
            bias: (1.5, 0.0),
            temp: (1.25, -16_000.0),
            volt: (0.8, 250.0),
            tx_power: (0.5, 0.0),
        };
        let (values, evidence) = decode_ddm_words_with(
            [0x5000, 0x8980, 0x0000, 0x0000],
            &coeffs,
            DDM_SOURCE_FACTORY,
        );
        assert!(values[0].unwrap().is_finite());
        assert!(values[1].unwrap().is_finite());
        assert_eq!(values[2], Some(0.0));
        assert_eq!(values[3], None);
        let tx = &evidence["tx_power_dbm"];
        assert!(tx.raw.is_none());
        assert_eq!(tx.reason.as_deref(), Some("laser_off"));
    }

    #[test]
    fn temp_comp_updates_only_enabled_channels_skips_unchanged_and_retries_safely() {
        use fttr_core::zte_calibration::{
            UX3326_APC_LUT_OFFSET, UX3326_APC_SCAN_ENABLE_OFFSET, UX3326_APD_LUT_OFFSET,
            UX3326_APD_SCAN_ENABLE_OFFSET, UX3326_BIAS_LUT_OFFSET, UX3326_BIAS_SCAN_ENABLE_OFFSET,
            UX3326_MOD_LUT_OFFSET, UX3326_MOD_SCAN_ENABLE_OFFSET,
        };
        use std::cell::RefCell;

        let mut buf = vec![0u8; UX3326_CAL_CRC_LEN];
        buf[UX3326_BIAS_SCAN_ENABLE_OFFSET] = 0;
        buf[UX3326_MOD_SCAN_ENABLE_OFFSET] = 1;
        buf[UX3326_APC_SCAN_ENABLE_OFFSET] = 0;
        buf[UX3326_APD_SCAN_ENABLE_OFFSET] = 1;
        for i in 0..84usize {
            let bias = 999u16;
            let apc = 130u16;
            let mod_code = match i {
                41 => 256u16,
                44 => 264u16,
                _ => 250u16,
            };
            let apd_code = match i {
                41 => 265u16,
                44 => 269u16,
                _ => 260u16,
            };
            buf[UX3326_BIAS_LUT_OFFSET + i * 2..UX3326_BIAS_LUT_OFFSET + i * 2 + 2]
                .copy_from_slice(&bias.to_le_bytes());
            buf[UX3326_APC_LUT_OFFSET + i * 2..UX3326_APC_LUT_OFFSET + i * 2 + 2]
                .copy_from_slice(&apc.to_le_bytes());
            buf[UX3326_MOD_LUT_OFFSET + i * 2..UX3326_MOD_LUT_OFFSET + i * 2 + 2]
                .copy_from_slice(&mod_code.to_le_bytes());
            buf[UX3326_APD_LUT_OFFSET + i * 2..UX3326_APD_LUT_OFFSET + i * 2 + 2]
                .copy_from_slice(&apd_code.to_le_bytes());
        }
        let table = TempCompTable::from_record_bytes(&buf).unwrap();
        let coeffs = DdmCoefficients {
            bias: (1.278, 0.0),
            temp: (1.871_852, -27_044.4),
            volt: (0.917, 168.0),
            tx_power: (0.772, 0.0),
        };
        assert_eq!(temp_celsius_from_raw(0x5240, &coeffs), 48);

        let regs = RefCell::new([0u8; 0x28]);
        // Init at idx=41: mod=256 (0x40,0x00), apd=265 (0x42,0x01); apc=302 untouched.
        regs.borrow_mut()[0x06] = 0x40;
        regs.borrow_mut()[0x07] = 0x00;
        regs.borrow_mut()[0x08] = 0x4b;
        regs.borrow_mut()[0x09] = 0x02;
        regs.borrow_mut()[0x1e] = 0x42;
        regs.borrow_mut()[0x1f] = 0x01;

        let writes = RefCell::new(Vec::<(u8, u8)>::new());
        let reg_reads = RefCell::new(0u32);
        let temp_reads = RefCell::new(0u32);
        let invalidations = RefCell::new(0u32);
        let fail_apd = RefCell::new(false);
        let t0 = Instant::now();
        let mut comp = TempComp::default();

        struct FakePairIo<'a> {
            regs: &'a RefCell<[u8; 0x28]>,
            writes: &'a RefCell<Vec<(u8, u8)>>,
            reg_reads: &'a RefCell<u32>,
            fail_apd: &'a RefCell<bool>,
        }
        impl CodePairIo for FakePairIo<'_> {
            fn read_reg(&mut self, r: u8) -> io::Result<u8> {
                *self.reg_reads.borrow_mut() += 1;
                Ok(self.regs.borrow()[r as usize])
            }
            fn write_reg(&mut self, r: u8, v: u8) -> io::Result<()> {
                if *self.fail_apd.borrow() && r == 0x1e {
                    return Err(io::Error::other("i2c write failed"));
                }
                self.writes.borrow_mut().push((r, v));
                self.regs.borrow_mut()[r as usize] = v;
                Ok(())
            }
            fn settle(&mut self) {}
        }

        let run = |comp: &mut TempComp, now: Instant, allowed: bool, gen: u64, raw: u16| {
            let mut pair_io = FakePairIo {
                regs: &regs,
                writes: &writes,
                reg_reads: &reg_reads,
                fail_apd: &fail_apd,
            };
            comp.poll_with(
                now,
                allowed,
                gen,
                &table,
                &coeffs,
                || {
                    *temp_reads.borrow_mut() += 1;
                    Ok(raw)
                },
                &mut pair_io,
                || *invalidations.borrow_mut() += 1,
            )
        };

        // Not allowed: zero I/O.
        run(&mut comp, t0, false, 1, 0x5240).unwrap();
        assert_eq!(*temp_reads.borrow(), 0);

        // First allowed check at 48C (idx=44): updates mod=264 and apd=269, never touches bias/apc.
        run(&mut comp, t0, true, 1, 0x5240).unwrap();
        assert_eq!(
            *writes.borrow(),
            [(0x06, 0x42), (0x07, 0x00), (0x1e, 0x43), (0x1f, 0x01)]
        );
        assert_eq!(regs.borrow()[0x08], 0x4b);
        assert_eq!(regs.borrow()[0x09], 0x02);
        assert_eq!(*invalidations.borrow(), 1);
        assert_eq!(comp.last_temp_index, Some(44));

        // Within 60 s cadence: zero I/O.
        let tr = *temp_reads.borrow();
        run(&mut comp, t0 + Duration::from_secs(59), true, 1, 0x5240).unwrap();
        assert_eq!(*temp_reads.borrow(), tr);

        // At 60 s with unchanged index: reads temp once, zero register pair reads/writes.
        let rr = *reg_reads.borrow();
        writes.borrow_mut().clear();
        run(&mut comp, t0 + Duration::from_secs(60), true, 1, 0x5240).unwrap();
        assert_eq!(*temp_reads.borrow(), tr + 1);
        assert_eq!(*reg_reads.borrow(), rr);
        assert!(writes.borrow().is_empty());

        // New init generation forces immediate check and retains last_temp_index=None on partial failure.
        *fail_apd.borrow_mut() = true;
        regs.borrow_mut()[0x06] = 0x40;
        regs.borrow_mut()[0x07] = 0x00;
        regs.borrow_mut()[0x1e] = 0x42;
        regs.borrow_mut()[0x1f] = 0x01;
        assert!(run(&mut comp, t0 + Duration::from_secs(61), true, 2, 0x5240).is_err());
        assert_eq!(comp.last_temp_index, None);
        assert_eq!(*invalidations.borrow(), 2); // mod succeeded before apd failed

        // Must NOT hammer I2C before the next 60 s cycle after a failure.
        let tr2 = *temp_reads.borrow();
        run(&mut comp, t0 + Duration::from_secs(62), true, 2, 0x5240).unwrap();
        assert_eq!(*temp_reads.borrow(), tr2);

        // Next 60 s cycle retries and finishes apd cleanly.
        *fail_apd.borrow_mut() = false;
        writes.borrow_mut().clear();
        run(&mut comp, t0 + Duration::from_secs(121), true, 2, 0x5240).unwrap();
        assert_eq!(*writes.borrow(), [(0x1e, 0x43), (0x1f, 0x01)]);
        assert_eq!(comp.last_temp_index, Some(44));
    }
}
