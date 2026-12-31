// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! GPON SerDes register programming and shared PLL readiness.

use super::regs::*;
use super::{super::profile::Serdes, FppRegIo};
use std::{
    io, thread,
    time::{Duration, Instant},
};

const SETTLE: Duration = Duration::from_millis(20);
const POLL_INTERVAL: Duration = Duration::from_millis(2);
// Local startup budget for PLL lock polling.
const LOCK_TIMEOUT: Duration = Duration::from_millis(200);
const PLL_LOCK_READY: u32 = 1;

pub(super) fn initialize(dev: &impl FppRegIo, serdes: Serdes) -> io::Result<(u32, u32)> {
    match serdes {
        Serdes::Rev8221Native => init_gpon_pon_serdes_native(dev),
        Serdes::FfffNative => run(dev, GPON_SERDES_FFFF_PROFILE, &[], SETTLE),
    }
}

/// Initialize the diagnostic 8221 table and wait for `com_pll_lock_ready`.
pub fn init_gpon_pon_serdes(dev: &impl FppRegIo) -> io::Result<(u32, u32)> {
    run(dev, GPON_SERDES_8221_PROFILE, &[], Duration::ZERO)
}

/// Initialize the 8221 SerDes in native 1.244G mode and wait for PLL lock.
pub fn init_gpon_pon_serdes_native(dev: &impl FppRegIo) -> io::Result<(u32, u32)> {
    run(
        dev,
        GPON_SERDES_8221_PROFILE,
        GPON_SERDES_8221_NATIVE_OVERRIDES,
        SETTLE,
    )
}

fn run(
    dev: &impl FppRegIo,
    table: &[(u32, u32)],
    overrides: &[(u32, u32)],
    settle: Duration,
) -> io::Result<(u32, u32)> {
    for &(reg, value) in table {
        let value = overrides
            .iter()
            .find_map(|&(addr, value)| (addr == reg).then_some(value))
            .unwrap_or(value);
        dev.reg_write(reg, value)?;
    }
    let ctrl = dev.reg_read(REG_PON_SERDES_CTRL)?;
    dev.reg_write(REG_PON_SERDES_CTRL, ctrl | 1)?;
    let start = Instant::now();
    if !settle.is_zero() {
        thread::sleep(settle);
    }
    // Poll the PLL lock bit after enabling the SerDes.
    let pll = wait_for_pll(
        || dev.reg_read(REG_PON_SERDES_PLL),
        || start.elapsed(),
        thread::sleep,
    )?;
    // Preserve RX/LOS/CDR visibility; this Linux runtime does not gate startup on CDR.
    Ok((pll, dev.reg_read(REG_PON_SERDES_RX)?))
}

fn wait_for_pll(
    mut read: impl FnMut() -> io::Result<u32>,
    elapsed: impl Fn() -> Duration,
    mut sleep: impl FnMut(Duration),
) -> io::Result<u32> {
    loop {
        let pll = read()?;
        let waited = elapsed();
        if pll & PLL_LOCK_READY != 0 && waited <= LOCK_TIMEOUT {
            return Ok(pll);
        }
        let remaining = LOCK_TIMEOUT.saturating_sub(waited);
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("PON SerDes PLL lock timeout after {waited:?}: {pll:#010x}"),
            ));
        }
        sleep(POLL_INTERVAL.min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn accepts_already_locked_and_late_lock_within_budget() {
        for lock_at in [SETTLE, Duration::from_millis(56), LOCK_TIMEOUT] {
            let clock = Cell::new(SETTLE);
            let word = wait_for_pll(
                || Ok(0x80 | u32::from(clock.get() >= lock_at)),
                || clock.get(),
                |step| clock.set(clock.get() + step),
            )
            .unwrap();
            assert_eq!(word, 0x81);
            assert_eq!(clock.get(), lock_at);
        }
    }

    #[test]
    fn expires_without_lock_and_reports_last_status() {
        let clock = Cell::new(SETTLE);
        let err = wait_for_pll(
            || Ok(0xc674_bb80),
            || clock.get(),
            |step| clock.set(clock.get() + step),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(clock.get(), LOCK_TIMEOUT);
        assert!(err.to_string().contains("0xc674bb80"));
    }

    #[test]
    fn does_not_accept_lock_first_seen_after_deadline() {
        let err = wait_for_pll(
            || Ok(PLL_LOCK_READY),
            || LOCK_TIMEOUT + POLL_INTERVAL,
            |_| panic!("deadline already expired"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn does_not_retry_register_errors() {
        let err = wait_for_pll(
            || Err(io::Error::from(io::ErrorKind::BrokenPipe)),
            || SETTLE,
            |_| panic!("must not retry read errors"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
