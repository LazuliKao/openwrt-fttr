// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Strictly read-only JFFS2 scanner and validator for ZTE per-unit optical
//! calibration records stored in flash partitions
//! (`parameter tags` / `usercfg`).
//!
//! Never mounts, writes, or modifies MTD partitions or optical hardware.

use flate2::read::ZlibDecoder;
use fttr_api::{NativeCalibrationTable, PlatformCalibrationProfile};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

mod ux3326s;
pub use ux3326s::UX3326S_READBACK_RANGES;

pub const UX3326_CAL_RAW_LEN: usize = 832;
pub const UX3326_CAL_DEFAULT_LEN: usize = 1336;
pub const UX3326_CAL_CRC_LEN: usize = 1344;
pub const UX3326_CAL_PAYLOAD_LEN: usize = 1340;
pub const UX3326_INIT_LEN: usize = 0x28;
pub const UX3326_CHIP_ID_OFFSET: usize = 0x27;
pub const UX3326_EXPECTED_CHIP_ID: u8 = 0x55;
pub const UX3326_BIAS_LUT_OFFSET: usize = 0x038;
pub const UX3326_MOD_LUT_OFFSET: usize = 0x0e0;
pub const UX3326_APD_LUT_OFFSET: usize = 0x188;
pub const UX3326_APC_LUT_OFFSET: usize = 0x230;
pub const UX3326_BIAS_COEFF_OFFSET: usize = 0x4d8;
pub const UX3326_TEMP_COEFF_OFFSET: usize = 0x4e8;
pub const UX3326_VOLT_COEFF_OFFSET: usize = 0x4f8;
pub const UX3326_TX_POWER_COEFF_OFFSET: usize = 0x508;
pub const UX3326_BIAS_SCAN_ENABLE_OFFSET: usize = 0x538;
pub const UX3326_MOD_SCAN_ENABLE_OFFSET: usize = 0x539;
pub const UX3326_APC_SCAN_ENABLE_OFFSET: usize = 0x53a;
pub const UX3326_APD_SCAN_ENABLE_OFFSET: usize = 0x53b;
pub const UX3326_BIAS_REG_BASE: u8 = 0x04;
pub const UX3326_MOD_REG_BASE: u8 = 0x06;
pub const UX3326_APC_REG_BASE: u8 = 0x08;
pub const UX3326_APD_REG_BASE: u8 = 0x1e;
pub const UX3326_TARGET_FILE: &[u8] = b"bob_ux3326.bin";

/// UX3326 temperature-compensation channel update order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TempCompChannel {
    Bias,
    Mod,
    Apd,
    Apc,
}

impl TempCompChannel {
    pub const ALL: [Self; 4] = [Self::Bias, Self::Mod, Self::Apd, Self::Apc];

    #[inline]
    pub const fn index(self) -> usize {
        match self {
            Self::Bias => 0,
            Self::Mod => 1,
            Self::Apd => 2,
            Self::Apc => 3,
        }
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bias => "bias",
            Self::Mod => "mod",
            Self::Apd => "apd",
            Self::Apc => "apc",
        }
    }

    #[inline]
    pub const fn reg_base(self) -> u8 {
        match self {
            Self::Bias => UX3326_BIAS_REG_BASE,
            Self::Mod => UX3326_MOD_REG_BASE,
            Self::Apd => UX3326_APD_REG_BASE,
            Self::Apc => UX3326_APC_REG_BASE,
        }
    }

    #[inline]
    pub const fn lut_offset(self) -> usize {
        match self {
            Self::Bias => UX3326_BIAS_LUT_OFFSET,
            Self::Mod => UX3326_MOD_LUT_OFFSET,
            Self::Apd => UX3326_APD_LUT_OFFSET,
            Self::Apc => UX3326_APC_LUT_OFFSET,
        }
    }

    #[inline]
    pub const fn scan_enable_offset(self) -> usize {
        match self {
            Self::Bias => UX3326_BIAS_SCAN_ENABLE_OFFSET,
            Self::Mod => UX3326_MOD_SCAN_ENABLE_OFFSET,
            Self::Apd => UX3326_APD_SCAN_ENABLE_OFFSET,
            Self::Apc => UX3326_APC_SCAN_ENABLE_OFFSET,
        }
    }
}

/// Validated per-channel UX3326 temperature-compensation lookup tables parsed
/// from a 1344-byte `bob_ux3326.bin` record. Disabled channels are stored as
/// `None` so they can never be written inadvertently.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TempCompTable {
    luts: [Option<[u16; crate::ux3326_temp_comp::LUT_LEN]>; 4],
}

impl TempCompTable {
    pub fn from_record_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < UX3326_CAL_CRC_LEN {
            return None;
        }
        let mut luts = [None; 4];
        for channel in TempCompChannel::ALL {
            let flag = *bytes.get(channel.scan_enable_offset())?;
            if flag > 1 {
                return None;
            }
            if flag == 0 {
                continue;
            }
            let base = channel.lut_offset();
            let mut table = [0u16; crate::ux3326_temp_comp::LUT_LEN];
            for (i, slot) in table.iter_mut().enumerate() {
                let code = u16_le(bytes, base + i * 2)?;
                if code > crate::ux3326_temp_comp::MAX_CODE10 {
                    return None;
                }
                *slot = code;
            }
            luts[channel.index()] = Some(table);
        }
        Some(Self { luts })
    }

    #[inline]
    pub fn is_enabled(&self, channel: TempCompChannel) -> bool {
        self.luts[channel.index()].is_some()
    }

    #[inline]
    pub fn any_enabled(&self) -> bool {
        self.luts.iter().any(Option::is_some)
    }

    #[inline]
    pub fn target_code(&self, channel: TempCompChannel, index: u8) -> Option<u16> {
        let lut = self.luts[channel.index()].as_ref()?;
        lut.get(usize::from(index)).copied()
    }
}

/// Linear DDM scaling coefficients `(slope, offset)` extracted from a 1344-byte
/// `bob_ux3326.bin` record (`0x4d8..0x517`, little-endian `f64` pairs).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DdmCoefficients {
    pub bias: (f64, f64),
    pub temp: (f64, f64),
    pub volt: (f64, f64),
    pub tx_power: (f64, f64),
}

impl DdmCoefficients {
    pub fn is_valid(&self) -> bool {
        [self.bias, self.temp, self.volt, self.tx_power]
            .into_iter()
            .all(|(slope, offset)| slope.is_finite() && offset.is_finite() && slope > 0.0)
    }

    pub fn from_record_bytes(bytes: &[u8]) -> Option<Self> {
        let pair = |off: usize| -> Option<(f64, f64)> {
            let slope = f64::from_le_bytes(bytes.get(off..off + 8)?.try_into().ok()?);
            let offset = f64::from_le_bytes(bytes.get(off + 8..off + 16)?.try_into().ok()?);
            Some((slope, offset))
        };
        let coeffs = Self {
            bias: pair(UX3326_BIAS_COEFF_OFFSET)?,
            temp: pair(UX3326_TEMP_COEFF_OFFSET)?,
            volt: pair(UX3326_VOLT_COEFF_OFFSET)?,
            tx_power: pair(UX3326_TX_POWER_COEFF_OFFSET)?,
        };
        coeffs.is_valid().then_some(coeffs)
    }
}

const JFFS2_MAGIC: u16 = 0x1985;
const JFFS2_NODETYPE_DIRENT: u16 = 0xe001;
const JFFS2_NODETYPE_INODE: u16 = 0xe002;
const JFFS2_COMPR_NONE: u8 = 0;
const JFFS2_COMPR_ZLIB: u8 = 6;
const MAX_MTD_READ_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CAL_FILE_BYTES: usize = 64 * 1024;

/// Standard reflected IEEE CRC-32 (`0x04c11db7`, init `0xffffffff`, xorout `0xffffffff`).
pub fn ieee_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    !crc
}

/// Extracted read-only JFFS2 file bytes and the MTD offset of its latest inode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedJffs2File {
    pub offset: u32,
    pub bytes: Vec<u8>,
}

fn u16_le(data: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(off..off + 2)?.try_into().ok()?))
}

fn u32_le(data: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(off..off + 4)?.try_into().ok()?))
}

struct InodeFragment {
    version: u32,
    mtd_offset: usize,
    file_offset: usize,
    csize: usize,
    dsize: usize,
    compr: u8,
    isize: usize,
    data_offset: usize,
}

/// Scan a little-endian JFFS2 partition image strictly read-only for `target_name`.
/// Handles unlinked/overwritten dirents and raw (`0`) or zlib (`6`) inode fragments.
pub fn extract_jffs2_file(data: &[u8], target_name: &[u8]) -> Option<ExtractedJffs2File> {
    let mut off = 0usize;
    let mut latest_dirent: Option<(u32, u32)> = None; // (version, ino)
    let mut fragments: Vec<(u32, InodeFragment)> = Vec::new();

    while off + 12 <= data.len() {
        let Some(magic) = u16_le(data, off) else {
            break;
        };
        let Some(nodetype) = u16_le(data, off + 2) else {
            break;
        };
        let Some(totlen) = u32_le(data, off + 4).map(|v| v as usize) else {
            break;
        };
        if magic != JFFS2_MAGIC || totlen < 12 || off.saturating_add(totlen) > data.len() {
            let Some(next) = data[off.saturating_add(2)..]
                .windows(2)
                .position(|w| w == [0x85, 0x19])
            else {
                break;
            };
            off = off + 2 + next;
            continue;
        }
        if nodetype == JFFS2_NODETYPE_DIRENT && totlen >= 40 {
            if let (Some(version), Some(ino)) = (u32_le(data, off + 16), u32_le(data, off + 20)) {
                let nsize = data[off + 28] as usize;
                if 40 + nsize <= totlen && &data[off + 40..off + 40 + nsize] == target_name {
                    if latest_dirent.is_none_or(|(prev_ver, _)| version >= prev_ver) {
                        latest_dirent = Some((version, ino));
                    }
                }
            }
        } else if nodetype == JFFS2_NODETYPE_INODE && totlen >= 68 {
            if let (
                Some(ino),
                Some(version),
                Some(isize),
                Some(file_offset),
                Some(csize),
                Some(dsize),
            ) = (
                u32_le(data, off + 12),
                u32_le(data, off + 16),
                u32_le(data, off + 28),
                u32_le(data, off + 44),
                u32_le(data, off + 48),
                u32_le(data, off + 52),
            ) {
                let compr = data[off + 56];
                let csize = csize as usize;
                let dsize = dsize as usize;
                let isize = isize as usize;
                if isize <= MAX_CAL_FILE_BYTES
                    && dsize <= MAX_CAL_FILE_BYTES
                    && 68usize.saturating_add(csize) <= totlen
                {
                    fragments.push((
                        ino,
                        InodeFragment {
                            version,
                            mtd_offset: off,
                            file_offset: file_offset as usize,
                            csize,
                            dsize,
                            compr,
                            isize,
                            data_offset: off + 68,
                        },
                    ));
                }
            }
        }
        off = off.saturating_add((totlen + 3) & !3);
    }

    let (_, target_ino) = latest_dirent?;
    if target_ino == 0 {
        return None;
    }
    let mut matching: Vec<InodeFragment> = fragments
        .into_iter()
        .filter_map(|(ino, frag)| (ino == target_ino).then_some(frag))
        .collect();
    if matching.is_empty() {
        return None;
    }
    matching.sort_by_key(|frag| frag.version);
    let final_size = matching.last()?.isize;
    let last_mtd_offset = matching.last()?.mtd_offset;
    if final_size == 0 || final_size > MAX_CAL_FILE_BYTES {
        return None;
    }
    let mut out = vec![0u8; final_size];
    for frag in matching {
        if frag.file_offset >= final_size || frag.dsize == 0 {
            continue;
        }
        let end = frag.file_offset.saturating_add(frag.dsize).min(final_size);
        let copy_len = end - frag.file_offset;
        let raw = data.get(frag.data_offset..frag.data_offset + frag.csize)?;
        let decoded = match frag.compr {
            JFFS2_COMPR_NONE => {
                if raw.len() < copy_len {
                    return None;
                }
                raw[..copy_len].to_vec()
            }
            JFFS2_COMPR_ZLIB => {
                let mut decoder = ZlibDecoder::new(raw);
                let mut buf = Vec::with_capacity(frag.dsize);
                decoder.read_to_end(&mut buf).ok()?;
                if buf.len() < copy_len {
                    return None;
                }
                buf.truncate(copy_len);
                buf
            }
            _ => return None,
        };
        out[frag.file_offset..end].copy_from_slice(&decoded);
    }
    Some(ExtractedJffs2File {
        offset: last_mtd_offset.min(u32::MAX as usize) as u32,
        bytes: out,
    })
}

/// Parse `/proc/mtd` lines and return `(dev_name, partition_label)` pairs matching `labels`.
fn find_mtd_partitions(proc_mtd: &str, labels: &[&str]) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for label in labels {
        for line in proc_mtd.lines() {
            let Some((dev, rest)) = line.split_once(':') else {
                continue;
            };
            let Some(start) = rest.find('"') else {
                continue;
            };
            let Some(end) = rest[start + 1..].find('"') else {
                continue;
            };
            let name = &rest[start + 1..start + 1 + end];
            if name == *label {
                found.push((dev.trim().to_owned(), name.to_owned()));
            }
        }
    }
    found
}

/// Build a read-only `NativeCalibrationTable` descriptor from raw `bob_ux3326.bin` bytes.
pub fn table_from_bytes(source: String, offset: u32, bytes: &[u8]) -> NativeCalibrationTable {
    let chip_id = bytes.get(UX3326_CHIP_ID_OFFSET).copied();
    calibration_table(source, offset, bytes, FactoryFormat::Ux3326, chip_id)
}

/// Per-unit record types; stock default templates are not per-unit records.
#[derive(Clone, Copy, Debug)]
pub enum FactoryFormat {
    Ux3326,
    Ux3326s,
}

impl FactoryFormat {
    const fn filename(self) -> &'static str {
        match self {
            Self::Ux3326 => "bob_ux3326.bin",
            Self::Ux3326s => "bob_ux3326s.bin",
        }
    }

    const fn record_len(self) -> usize {
        match self {
            Self::Ux3326 => UX3326_CAL_CRC_LEN,
            Self::Ux3326s => 0x1670,
        }
    }

    /// Inspect a factory record inside an offline JFFS2 image without touching hardware.
    pub fn inspect_image(self, path: &Path) -> io::Result<NativeCalibrationTable> {
        let record = self.read_image(path)?;
        Ok(self.inspect_record(record.offset, &record.bytes))
    }

    fn read_image(self, path: &Path) -> io::Result<ExtractedJffs2File> {
        let data = read_mtd_limited(path)?;
        extract_jffs2_file(&data, self.filename().as_bytes()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} not found in JFFS2 image", self.filename()),
            )
        })
    }

    /// Inspect one raw record; input is bounded even for non-regular files.
    pub fn inspect_file(self, path: &Path) -> io::Result<NativeCalibrationTable> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take((self.record_len() + 1) as u64)
            .read_to_end(&mut bytes)?;
        Ok(self.inspect_record(0, &bytes))
    }

    fn inspect_record(self, offset: u32, bytes: &[u8]) -> NativeCalibrationTable {
        let source = self.filename().into();
        match self {
            Self::Ux3326 => ux3326_factory_table(source, offset, bytes),
            Self::Ux3326s => calibration_table(source, offset, bytes, self, None),
        }
    }
}

/// Check the UX3326S layout and optionally compare a pre-latch register capture.
/// The capture is seven contiguous ranges in plan order, without headers or page selectors.
pub fn check_ux3326s_olt_layout(path: &Path, readback: Option<&Path>) -> io::Result<usize> {
    let record = FactoryFormat::Ux3326s.read_image(path)?;
    let plan = ux3326s::build_register_plan(&record.bytes)?;
    let count: usize = plan.iter().map(Vec::len).sum();
    if let Some(path) = readback {
        let mut bytes = Vec::with_capacity(count + 1);
        File::open(path)?
            .take((count + 1) as u64)
            .read_to_end(&mut bytes)?;
        ux3326s::verify_readback(&plan, &bytes)?;
    }
    Ok(count)
}

fn calibration_table(
    source: String,
    offset: u32,
    bytes: &[u8],
    format: FactoryFormat,
    chip_id: Option<u8>,
) -> NativeCalibrationTable {
    let sha256 = Some(crate::sha256_hex(bytes));
    let record_len = format.record_len();
    if bytes.len() != record_len {
        return NativeCalibrationTable {
            source,
            offset,
            size: bytes.len() as u32,
            payload_bytes: 0,
            chip_id,
            sha256,
            valid: false,
            error: Some(format!(
                "unexpected {} length {} (expected {record_len})",
                format.filename(),
                bytes.len()
            )),
        };
    }
    let payload_len = record_len - 4;
    let crc_calc = ieee_crc32(&bytes[..payload_len]);
    let crc_stored =
        u32::from_le_bytes(bytes[payload_len..].try_into().expect("exact 4-byte slice"));
    let valid = crc_calc == crc_stored;
    NativeCalibrationTable {
        source,
        offset,
        size: record_len as u32,
        payload_bytes: payload_len as u32,
        chip_id,
        sha256,
        valid,
        error: (!valid).then(|| {
            format!("IEEE CRC-32 mismatch (calculated {crc_calc:#010x}, stored {crc_stored:#010x})")
        }),
    }
}

fn ux3326_factory_table(source: String, offset: u32, bytes: &[u8]) -> NativeCalibrationTable {
    let mut table = table_from_bytes(source, offset, bytes);
    if table.valid && table.chip_id != Some(UX3326_EXPECTED_CHIP_ID) {
        table.valid = false;
        table.error = Some(format!(
            "unexpected factory bob_ux3326.bin chip_id {:#04x} (expected {UX3326_EXPECTED_CHIP_ID:#04x})",
            table.chip_id.unwrap_or_default()
        ));
    }
    table
}

fn read_mtd_limited(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_MTD_READ_BYTES).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Validated per-unit `bob_ux3326.bin` calibration record loaded read-only from MTD.
#[derive(Clone, Debug)]
pub struct FactoryRecord {
    pub table: NativeCalibrationTable,
    pub bytes: Vec<u8>,
}

impl FactoryRecord {
    /// First 40 bytes (`0x00..=0x27`) programmed into UX3326 over I2C1 @ `0x60`.
    pub fn init_block(&self) -> &[u8; UX3326_INIT_LEN] {
        self.bytes[..UX3326_INIT_LEN]
            .try_into()
            .expect("validated bob_ux3326.bin is at least 1344 bytes")
    }

    /// Validated per-unit linear DDM coefficients from `0x4d8..0x517`.
    pub fn ddm_coefficients(&self) -> Option<DdmCoefficients> {
        DdmCoefficients::from_record_bytes(&self.bytes)
    }

    /// Validated per-channel temperature-compensation LUTs and `scan_enable` flags.
    pub fn temp_comp_table(&self) -> Option<TempCompTable> {
        TempCompTable::from_record_bytes(&self.bytes)
    }
}

/// Strictly read-only lookup of per-unit `bob_ux3326.bin` from JFFS2 partitions
/// (`parameter tags` first, then `usercfg`). Returns `NativeCalibrationTable`.
pub fn inspect_factory_table() -> NativeCalibrationTable {
    inspect_factory_table_inner().0
}

/// Load a validated per-unit `bob_ux3326.bin` (1344 B, valid IEEE CRC-32, chip ID `0x55`).
pub fn load_factory_record() -> Result<FactoryRecord, NativeCalibrationTable> {
    let (table, bytes) = inspect_factory_table_inner();
    match bytes {
        Some(bytes) => Ok(FactoryRecord { table, bytes }),
        None => Err(table),
    }
}

fn inspect_factory_table_inner() -> (NativeCalibrationTable, Option<Vec<u8>>) {
    let proc_mtd = match fs::read_to_string("/proc/mtd") {
        Ok(text) => text,
        Err(err) => {
            return (
                NativeCalibrationTable {
                    source: "/proc/mtd".into(),
                    offset: 0,
                    size: 0,
                    payload_bytes: 0,
                    chip_id: None,
                    sha256: None,
                    valid: false,
                    error: Some(format!("failed to read /proc/mtd: {err}")),
                },
                None,
            );
        }
    };
    let partitions = find_mtd_partitions(&proc_mtd, &["parameter tags", "usercfg"]);
    if partitions.is_empty() {
        return (
            NativeCalibrationTable {
                source: "mtd:parameter tags/usercfg".into(),
                offset: 0,
                size: 0,
                payload_bytes: 0,
                chip_id: None,
                sha256: None,
                valid: false,
                error: Some(
                    "calibration partition missing: neither 'parameter tags' nor 'usercfg' found in /proc/mtd".into(),
                ),
            },
            None,
        );
    }
    let mut last_error = "bob_ux3326.bin not found in parameter tags or usercfg".to_owned();
    let mut fallback_invalid: Option<NativeCalibrationTable> = None;

    for (dev, label) in partitions {
        let ro_path = format!("/dev/{dev}ro");
        let source = format!("{ro_path} ({label}):bob_ux3326.bin");
        let data = match read_mtd_limited(Path::new(&ro_path)) {
            Ok(bytes) => bytes,
            Err(err) => {
                last_error = format!("failed to read {ro_path}: {err}");
                continue;
            }
        };
        let Some(extracted) = extract_jffs2_file(&data, UX3326_TARGET_FILE) else {
            continue;
        };
        let table = ux3326_factory_table(source, extracted.offset, &extracted.bytes);
        if table.valid {
            return (table, Some(extracted.bytes));
        }
        if fallback_invalid.is_none() {
            fallback_invalid = Some(table);
        }
    }

    (
        fallback_invalid.unwrap_or(NativeCalibrationTable {
            source: "mtd:parameter tags/usercfg".into(),
            offset: 0,
            size: 0,
            payload_bytes: 0,
            chip_id: None,
            sha256: None,
            valid: false,
            error: Some(last_error),
        }),
        None,
    )
}

pub fn calibration_profile() -> PlatformCalibrationProfile {
    PlatformCalibrationProfile::Factory
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::Write;

    fn push_padded(buf: &mut Vec<u8>, node: &[u8]) {
        buf.extend_from_slice(node);
        while buf.len() % 4 != 0 {
            buf.push(0xff);
        }
    }

    fn build_dirent(version: u32, ino: u32, name: &[u8]) -> Vec<u8> {
        let totlen = (40 + name.len()) as u32;
        let mut node = vec![0u8; totlen as usize];
        node[0..2].copy_from_slice(&JFFS2_MAGIC.to_le_bytes());
        node[2..4].copy_from_slice(&JFFS2_NODETYPE_DIRENT.to_le_bytes());
        node[4..8].copy_from_slice(&totlen.to_le_bytes());
        node[16..20].copy_from_slice(&version.to_le_bytes());
        node[20..24].copy_from_slice(&ino.to_le_bytes());
        node[28] = name.len() as u8;
        node[40..40 + name.len()].copy_from_slice(name);
        node
    }

    fn build_inode(ino: u32, version: u32, isize: usize, compr: u8, payload: &[u8]) -> Vec<u8> {
        let encoded = if compr == JFFS2_COMPR_ZLIB {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(payload).unwrap();
            enc.finish().unwrap()
        } else {
            payload.to_vec()
        };
        let totlen = (68 + encoded.len()) as u32;
        let mut node = vec![0u8; totlen as usize];
        node[0..2].copy_from_slice(&JFFS2_MAGIC.to_le_bytes());
        node[2..4].copy_from_slice(&JFFS2_NODETYPE_INODE.to_le_bytes());
        node[4..8].copy_from_slice(&totlen.to_le_bytes());
        node[12..16].copy_from_slice(&ino.to_le_bytes());
        node[16..20].copy_from_slice(&version.to_le_bytes());
        node[28..32].copy_from_slice(&(isize as u32).to_le_bytes());
        node[44..48].copy_from_slice(&0u32.to_le_bytes());
        node[48..52].copy_from_slice(&(encoded.len() as u32).to_le_bytes());
        node[52..56].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        node[56] = compr;
        node[68..].copy_from_slice(&encoded);
        node
    }

    #[test]
    fn extracts_latest_zlib_jffs2_bob_ux3326_and_validates_crc() {
        let mut valid = vec![0x22u8; UX3326_CAL_CRC_LEN];
        valid[UX3326_CHIP_ID_OFFSET] = 0x55;
        let crc = ieee_crc32(&valid[..UX3326_CAL_PAYLOAD_LEN]);
        valid[UX3326_CAL_PAYLOAD_LEN..].copy_from_slice(&crc.to_le_bytes());

        let stale = vec![0x11u8; UX3326_CAL_CRC_LEN];
        let mut img = Vec::new();
        push_padded(&mut img, &build_dirent(1, 2, UX3326_TARGET_FILE));
        push_padded(
            &mut img,
            &build_inode(2, 1, stale.len(), JFFS2_COMPR_NONE, &stale),
        );
        let expected_offset = img.len() as u32;
        push_padded(
            &mut img,
            &build_inode(2, 2, valid.len(), JFFS2_COMPR_ZLIB, &valid),
        );
        // Simulate trailing erased flash bytes after the last JFFS2 node.
        img.extend(std::iter::repeat_n(0xffu8, 128));

        let extracted = extract_jffs2_file(&img, UX3326_TARGET_FILE).unwrap();
        assert_eq!(extracted.offset, expected_offset);
        assert_eq!(extracted.bytes, valid);

        let table = table_from_bytes("test".into(), extracted.offset, &extracted.bytes);
        assert!(table.valid);
        assert_eq!(table.chip_id, Some(0x55));
        assert_eq!(table.size, 1344);
        assert_eq!(table.payload_bytes, 1340);
        assert!(table.error.is_none());

        let mut corrupt = valid.clone();
        corrupt[10] ^= 0xff;
        let bad = table_from_bytes("test".into(), 0, &corrupt);
        assert!(!bad.valid);
        assert!(bad.error.as_deref().unwrap().contains("CRC-32 mismatch"));
    }

    #[test]
    fn parses_and_validates_ddm_coefficients() {
        let mut buf = vec![0xffu8; UX3326_CAL_CRC_LEN];
        let write_pair = |dst: &mut [u8], off: usize, s: f64, o: f64| {
            dst[off..off + 8].copy_from_slice(&s.to_le_bytes());
            dst[off + 8..off + 16].copy_from_slice(&o.to_le_bytes());
        };
        assert!(DdmCoefficients::from_record_bytes(&buf).is_none());

        write_pair(&mut buf, UX3326_BIAS_COEFF_OFFSET, 1.278, 0.0);
        write_pair(&mut buf, UX3326_TEMP_COEFF_OFFSET, 1.871852, -27044.4);
        write_pair(&mut buf, UX3326_VOLT_COEFF_OFFSET, 0.917, 168.0);
        write_pair(&mut buf, UX3326_TX_POWER_COEFF_OFFSET, 0.772, 0.0);

        let coeffs = DdmCoefficients::from_record_bytes(&buf).unwrap();
        assert_eq!(coeffs.bias, (1.278, 0.0));
        assert_eq!(coeffs.temp, (1.871852, -27044.4));
        assert_eq!(coeffs.volt, (0.917, 168.0));
        assert_eq!(coeffs.tx_power, (0.772, 0.0));

        // Non-positive slope must be rejected.
        write_pair(&mut buf, UX3326_TX_POWER_COEFF_OFFSET, 0.0, 0.0);
        assert!(DdmCoefficients::from_record_bytes(&buf).is_none());
    }

    #[test]
    fn parses_temp_comp_tables_and_validates_offsets() {
        let mut buf = vec![0u8; UX3326_CAL_CRC_LEN];
        // Observed scan_enable = [bias=0, mod=1, apc=0, apd=1].
        buf[UX3326_BIAS_SCAN_ENABLE_OFFSET] = 0;
        buf[UX3326_MOD_SCAN_ENABLE_OFFSET] = 1;
        buf[UX3326_APC_SCAN_ENABLE_OFFSET] = 0;
        buf[UX3326_APD_SCAN_ENABLE_OFFSET] = 1;
        // Put invalid >1023 values in disabled channels; must be ignored.
        buf[UX3326_BIAS_LUT_OFFSET..UX3326_BIAS_LUT_OFFSET + 2]
            .copy_from_slice(&0xffffu16.to_le_bytes());
        buf[UX3326_APC_LUT_OFFSET..UX3326_APC_LUT_OFFSET + 2]
            .copy_from_slice(&0xffffu16.to_le_bytes());

        for i in 0..crate::ux3326_temp_comp::LUT_LEN {
            let mod_code = match i {
                41 => 256u16,
                44 => 264u16,
                _ => 220u16 + i as u16,
            };
            let apd_code = match i {
                41 => 265u16,
                44 => 269u16,
                _ => 200u16 + i as u16,
            };
            buf[UX3326_MOD_LUT_OFFSET + i * 2..UX3326_MOD_LUT_OFFSET + i * 2 + 2]
                .copy_from_slice(&mod_code.to_le_bytes());
            buf[UX3326_APD_LUT_OFFSET + i * 2..UX3326_APD_LUT_OFFSET + i * 2 + 2]
                .copy_from_slice(&apd_code.to_le_bytes());
        }

        let table = TempCompTable::from_record_bytes(&buf).unwrap();
        assert!(table.any_enabled());
        assert!(!table.is_enabled(TempCompChannel::Bias));
        assert!(table.is_enabled(TempCompChannel::Mod));
        assert!(!table.is_enabled(TempCompChannel::Apc));
        assert!(table.is_enabled(TempCompChannel::Apd));
        assert_eq!(table.target_code(TempCompChannel::Bias, 41), None);
        assert_eq!(table.target_code(TempCompChannel::Apc, 41), None);
        assert_eq!(table.target_code(TempCompChannel::Mod, 41), Some(256));
        assert_eq!(table.target_code(TempCompChannel::Apd, 41), Some(265));
        assert_eq!(table.target_code(TempCompChannel::Mod, 44), Some(264));
        assert_eq!(table.target_code(TempCompChannel::Apd, 44), Some(269));
        assert_eq!(table.target_code(TempCompChannel::Mod, 84), None);

        // Enabled channel with >1023 code must be rejected.
        let mut bad_code = buf.clone();
        bad_code[UX3326_MOD_LUT_OFFSET..UX3326_MOD_LUT_OFFSET + 2]
            .copy_from_slice(&1024u16.to_le_bytes());
        assert!(TempCompTable::from_record_bytes(&bad_code).is_none());

        // Non-boolean scan_enable flag must be rejected.
        let mut bad_flag = buf;
        bad_flag[UX3326_APD_SCAN_ENABLE_OFFSET] = 2;
        assert!(TempCompTable::from_record_bytes(&bad_flag).is_none());
    }

    #[test]
    fn parses_proc_mtd_partition_order() {
        let sample = "\
dev:    size   erasesize  name
mtd0: 00300000 00020000 \"u-boot\"
mtd2: 00200000 00020000 \"parameter tags\"
mtd4: 00800000 00020000 \"usercfg\"
";
        assert_eq!(
            find_mtd_partitions(sample, &["parameter tags", "usercfg"]),
            vec![
                ("mtd2".to_owned(), "parameter tags".to_owned()),
                ("mtd4".to_owned(), "usercfg".to_owned()),
            ]
        );
    }
    #[test]
    fn factory_formats_reject_cross_use_and_corruption() {
        let mut ux3326s = vec![0; 0x166c];
        ux3326s.extend_from_slice(&ieee_crc32(&ux3326s).to_le_bytes());
        let table = FactoryFormat::Ux3326s.inspect_record(0, &ux3326s);
        assert!(table.valid);
        assert_eq!(table.payload_bytes, 5740);
        assert_eq!(table.chip_id, None);
        assert!(!FactoryFormat::Ux3326.inspect_record(0, &ux3326s).valid);
        assert!(
            !FactoryFormat::Ux3326s
                .inspect_record(0, &ux3326s[..5740])
                .valid
        );
        ux3326s[5739] ^= 1;
        assert!(!FactoryFormat::Ux3326s.inspect_record(0, &ux3326s).valid);

        let mut ux3326 = vec![0; UX3326_CAL_PAYLOAD_LEN];
        ux3326[UX3326_CHIP_ID_OFFSET] = 0x27;
        ux3326.extend_from_slice(&ieee_crc32(&ux3326).to_le_bytes());
        assert!(table_from_bytes("test".into(), 0, &ux3326).valid);
        assert!(!FactoryFormat::Ux3326.inspect_record(0, &ux3326).valid);
    }
}
