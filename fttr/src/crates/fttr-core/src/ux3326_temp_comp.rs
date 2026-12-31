// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Pure, allocation-free UX3326 temperature-compensation primitives shared by
//! platforms that drive 10-bit `(code >> 2, code & 3)` register pairs from
//! 84-entry 2 °C lookup tables.

use std::{
    fmt, io,
    time::{Duration, Instant},
};

/// Standard UX3326 temperature lookup table length (`-38..=+126 °C` in 2 °C steps).
pub const LUT_LEN: usize = 84;
/// Maximum valid 10-bit DAC control code.
pub const MAX_CODE10: u16 = 0x03ff;
/// Default steady-state polling cadence shared by low-overhead runtimes.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);
/// Brief settle time before readback verification of a written register pair.
pub const DEFAULT_SETTLE: Duration = Duration::from_millis(2);

/// Encode a 10-bit UX3326 control code into its `(hi, lo)` register byte pair.
#[inline]
pub const fn encode_code10(code: u16) -> [u8; 2] {
    [(code >> 2) as u8, (code & 0x03) as u8]
}

/// Map an integer Celsius temperature to a UX3326 84-entry LUT index.
///
/// - When `clamp` is `true` (clamping out-of-range inputs):
///   `< -38` → `Some(0)`, `> 126` → `Some(83)`, else `Some(((t + 38) >> 1) + 1)`.
/// - When `clamp` is `false` (matching H3C HM2004-DU):
///   `idx = (t + 40) >> 1`; returns `Some(idx)` only for `0..84`, else `None`.
///
/// Both branches produce identical indices across `-38..=+126 °C`.
#[inline]
pub const fn temp_index_84(temp_celsius: i32, clamp: bool) -> Option<u8> {
    if clamp {
        if temp_celsius < -38 {
            Some(0)
        } else if temp_celsius > 126 {
            Some(83)
        } else {
            Some((((temp_celsius + 38) >> 1) + 1) as u8)
        }
    } else {
        let index = temp_celsius.saturating_add(40) >> 1;
        if index >= 0 && index < LUT_LEN as i32 {
            Some(index as u8)
        } else {
            None
        }
    }
}

/// Result of synchronizing a single 10-bit UX3326 register pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncOutcome {
    /// Live register pair already matched the target bytes; no writes performed.
    Unchanged,
    /// Target bytes were written and confirmed by readback.
    Updated,
}

/// Error returned by [`sync_code_pair`], distinguishing read failures from
/// write or readback-verification failures.
#[derive(Debug)]
pub enum SyncError {
    InvalidCode {
        code: u16,
    },
    Read(io::Error),
    Write(io::Error),
    VerifyMismatch {
        reg_base: u8,
        expected: [u8; 2],
        actual: [u8; 2],
    },
}

impl SyncError {
    pub fn into_io_error(self) -> io::Error {
        match self {
            Self::InvalidCode { code } => io::Error::new(
                io::ErrorKind::InvalidData,
                format!("UX3326 code {code} exceeds 10-bit max {MAX_CODE10}"),
            ),
            Self::Read(err) | Self::Write(err) => err,
            Self::VerifyMismatch {
                reg_base,
                expected,
                actual,
            } => io::Error::other(format!(
                "temperature code pair {reg_base:#04x}/{:#04x} readback mismatch: expected [{:#04x}, {:#04x}], got [{:#04x}, {:#04x}]",
                reg_base.wrapping_add(1),
                expected[0],
                expected[1],
                actual[0],
                actual[1],
            )),
        }
    }
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCode { code } => {
                write!(f, "UX3326 code {code} exceeds 10-bit max {MAX_CODE10}")
            }
            Self::Read(err) | Self::Write(err) => write!(f, "{err}"),
            Self::VerifyMismatch {
                reg_base,
                expected,
                actual,
            } => write!(
                f,
                "temperature code pair {reg_base:#04x}/{:#04x} readback mismatch: expected [{:#04x}, {:#04x}], got [{:#04x}, {:#04x}]",
                reg_base.wrapping_add(1),
                expected[0],
                expected[1],
                actual[0],
                actual[1],
            ),
        }
    }
}

impl std::error::Error for SyncError {}

/// Minimal byte-register I/O interface for [`sync_code_pair`], allowing a
/// single mutable hardware handle to perform both reads and writes without
/// split-borrow wrappers.
pub trait CodePairIo {
    fn read_reg(&mut self, reg: u8) -> io::Result<u8>;
    fn write_reg(&mut self, reg: u8, value: u8) -> io::Result<()>;
    fn settle(&mut self) {
        std::thread::sleep(DEFAULT_SETTLE);
    }
}

/// Compare a live 2-byte UX3326 register pair against `code`, skipping writes
/// when already matched, and verifying readback with one retry on mismatch to
/// tolerate concurrent I²C telemetry reads.
pub fn sync_code_pair(
    reg_base: u8,
    code: u16,
    io: &mut impl CodePairIo,
) -> Result<SyncOutcome, SyncError> {
    if code > MAX_CODE10 {
        return Err(SyncError::InvalidCode { code });
    }
    let reg_lo = reg_base.wrapping_add(1);
    let target = encode_code10(code);
    let current = [
        io.read_reg(reg_base).map_err(SyncError::Read)?,
        io.read_reg(reg_lo).map_err(SyncError::Read)?,
    ];
    if current == target {
        return Ok(SyncOutcome::Unchanged);
    }
    io.write_reg(reg_base, target[0])
        .map_err(SyncError::Write)?;
    io.write_reg(reg_lo, target[1]).map_err(SyncError::Write)?;
    io.settle();
    let mut actual = [
        io.read_reg(reg_base).map_err(SyncError::Write)?,
        io.read_reg(reg_lo).map_err(SyncError::Write)?,
    ];
    if actual != target {
        io.write_reg(reg_base, target[0])
            .map_err(SyncError::Write)?;
        io.write_reg(reg_lo, target[1]).map_err(SyncError::Write)?;
        io.settle();
        actual = [
            io.read_reg(reg_base).map_err(SyncError::Write)?,
            io.read_reg(reg_lo).map_err(SyncError::Write)?,
        ];
        if actual != target {
            return Err(SyncError::VerifyMismatch {
                reg_base,
                expected: target,
                actual,
            });
        }
    }
    Ok(SyncOutcome::Updated)
}

/// Minimal fixed-interval scheduler for temperature-compensation checks.
#[derive(Clone, Copy, Debug)]
pub struct CompensatorSchedule {
    next: Option<Instant>,
    interval: Duration,
}

impl Default for CompensatorSchedule {
    fn default() -> Self {
        Self::new(DEFAULT_INTERVAL)
    }
}

impl CompensatorSchedule {
    pub const fn new(interval: Duration) -> Self {
        Self {
            next: None,
            interval,
        }
    }

    pub fn reset(&mut self) {
        self.next = None;
    }

    /// Returns `true` and advances the deadline by `interval` if a check is due
    /// (or forced via `immediate`).
    pub fn claim(&mut self, now: Instant, immediate: bool) -> bool {
        if !immediate && self.next.is_some_and(|next| now < next) {
            return false;
        }
        self.next = Some(now + self.interval);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_10bit_codes_and_maps_temperatures_identically_in_range() {
        assert_eq!(encode_code10(256), [0x40, 0x00]);
        assert_eq!(encode_code10(264), [0x42, 0x00]);
        assert_eq!(encode_code10(265), [0x42, 0x01]);
        assert_eq!(encode_code10(269), [0x43, 0x01]);
        assert_eq!(encode_code10(1023), [0xff, 0x03]);

        for t in -38..=126 {
            assert_eq!(temp_index_84(t, true), temp_index_84(t, false), "t={t}");
        }
        assert_eq!(temp_index_84(-39, true), Some(0));
        assert_eq!(temp_index_84(-41, true), Some(0));
        assert_eq!(temp_index_84(-41, false), None);
        assert_eq!(temp_index_84(42, true), Some(41));
        assert_eq!(temp_index_84(48, true), Some(44));
        assert_eq!(temp_index_84(126, true), Some(83));
        assert_eq!(temp_index_84(128, true), Some(83));
        assert_eq!(temp_index_84(128, false), None);
    }

    #[test]
    fn sync_code_pair_skips_matching_retries_once_and_rejects_bad_codes() {
        struct FakePair {
            regs: [u8; 2],
            base: u8,
            writes: Vec<(u8, u8)>,
            reads: u32,
            torn_on_read: Option<u32>,
            always_zero: bool,
        }
        impl CodePairIo for FakePair {
            fn read_reg(&mut self, r: u8) -> io::Result<u8> {
                self.reads += 1;
                if self.always_zero || self.torn_on_read == Some(self.reads) {
                    return Ok(0);
                }
                Ok(self.regs[(r - self.base) as usize])
            }
            fn write_reg(&mut self, r: u8, v: u8) -> io::Result<()> {
                self.writes.push((r, v));
                self.regs[(r - self.base) as usize] = v;
                Ok(())
            }
            fn settle(&mut self) {}
        }

        let mut pair = FakePair {
            regs: [0x40, 0x00],
            base: 0x06,
            writes: Vec::new(),
            reads: 0,
            torn_on_read: None,
            always_zero: false,
        };
        assert_eq!(
            sync_code_pair(0x06, 256, &mut pair).unwrap(),
            SyncOutcome::Unchanged
        );
        assert!(pair.writes.is_empty());

        // Simulate one torn readback followed by clean write.
        pair.reads = 0;
        pair.torn_on_read = Some(3);
        assert_eq!(
            sync_code_pair(0x06, 264, &mut pair).unwrap(),
            SyncOutcome::Updated
        );
        assert_eq!(
            pair.writes,
            [(0x06, 0x42), (0x07, 0x00), (0x06, 0x42), (0x07, 0x00)]
        );

        // Persistent mismatch returns VerifyMismatch.
        let mut stuck = FakePair {
            regs: [0, 0],
            base: 0x1e,
            writes: Vec::new(),
            reads: 0,
            torn_on_read: None,
            always_zero: true,
        };
        let err = sync_code_pair(0x1e, 269, &mut stuck).unwrap_err();
        assert!(matches!(
            err,
            SyncError::VerifyMismatch { reg_base: 0x1e, .. }
        ));

        // Out-of-range code (> 1023) is rejected before any I/O.
        let err = sync_code_pair(0x06, 1024, &mut stuck).unwrap_err();
        assert!(matches!(err, SyncError::InvalidCode { code: 1024 }));
    }

    #[test]
    fn schedule_honors_interval_and_immediate_flag() {
        let mut sched = CompensatorSchedule::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(sched.claim(t0, false));
        assert!(!sched.claim(t0 + Duration::from_secs(59), false));
        assert!(sched.claim(t0 + Duration::from_secs(60), false));
        assert!(sched.claim(t0 + Duration::from_secs(61), true));
        sched.reset();
        assert!(sched.claim(t0 + Duration::from_secs(62), false));
    }
}
