// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Isolated-bench capture. Only the page selector is written.

use fttr_core::{
    zte_calibration::UX3326S_READBACK_RANGES,
    zte_offline::{ux3326_read_regs_at, ux3326_write_reg_at},
};
use openwrt_fttr::platform::zte_zx279201::{driver::zx279201_uapi::abi as zx279201, fpp};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::{FileTypeExt, OpenOptionsExt},
    path::Path,
    thread,
    time::Duration,
};

const BOARD_ID: &str = "zte,g100p-17n3-256m";
const ADDRESS: u16 = 0x60;
const PAGE_SELECT: u8 = 0x7f;
const MAIN_PAGE: u8 = 0x80;
const SIGNATURE_REGISTER: u8 = 0xc4;

pub(super) fn capture_to_file(bus: &str, output: &Path) -> io::Result<usize> {
    let dt = fs::read("/proc/device-tree/compatible")?;
    if !dt
        .split(|&byte| byte == 0)
        .any(|id| id == BOARD_ID.as_bytes())
    {
        return Err(io::Error::other("unsupported board for this bench probe"));
    }
    let adapter = bus
        .strip_prefix("/dev/i2c-")
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|n| bus == format!("/dev/i2c-{n}"))
        .ok_or_else(|| io::Error::other("expected canonical /dev/i2c-N"))?;
    if !fs::symlink_metadata(bus)?.file_type().is_char_device() {
        return Err(io::Error::other("I²C path is not a character device"));
    }
    fs::metadata(format!("/sys/bus/i2c/devices/i2c-{adapter}"))?;
    // I2C_RDWR itself does not arbitrate against a kernel client at the address.
    match fs::symlink_metadata(format!("/sys/bus/i2c/devices/{adapter}-0060")) {
        Ok(_) => return Err(io::Error::other("a kernel I²C client owns address 0x60")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err),
    }

    let dev = zx279201::Zx279201::open()?;
    let data = dev.with_register_transaction(|| {
        let info = dev.info()?;
        if info.version != zx279201::UAPI_VERSION
            || info.addr_mask != zx279201::ADDR_MASK
            || info.flags & zx279201::FLAG_TRANSPORT_READY == 0
            || dev.reg_read(fpp::REG_CHIP_ID)? >> 16 != 0xffff
        {
            return Err(io::Error::other("unexpected ZX279201 ABI or chip revision"));
        }
        dev.claim()?;
        let tx_dis = dev.reg_read(fpp::REG_OPT_TX_DIS)?;
        let dtx = fpp::DtxTxCfg(dev.reg_read(fpp::REG_DTX_TX_CFG)?);
        if tx_dis & 1 == 0 || dtx.tx_enabled() || !dtx.pondis_soft() {
            return Err(io::Error::other("hardware TX is not fully disarmed"));
        }
        capture(
            |reg, buf| ux3326_read_regs_at(bus, ADDRESS, reg, buf),
            |page| {
                ux3326_write_reg_at(bus, ADDRESS, PAGE_SELECT, page)?;
                thread::sleep(Duration::from_millis(5));
                Ok(())
            },
        )
    })?;

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output)?;
    file.write_all(&data)?;
    Ok(data.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn captures_ranges_in_order_and_restores_page() {
        let page = Cell::new(MAIN_PAGE);
        let selected = RefCell::new(Vec::new());
        let data = capture(
            |reg, buf| {
                match (reg, buf.len()) {
                    (PAGE_SELECT, 1) => buf[0] = page.get(),
                    (SIGNATURE_REGISTER, 7) => buf.copy_from_slice(b"UX3326S"),
                    _ => buf.fill(page.get()),
                }
                Ok(())
            },
            |value| {
                page.set(value);
                selected.borrow_mut().push(value);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            *selected.borrow(),
            [0x81, 0x82, 0x83, 0x84, 0x85, 0x80, 0x80, 0x80]
        );
        assert_eq!(data.len(), 500);
        assert_eq!(
            [data[0], data[105], data[210], data[263], data[316], data[348], data[392]],
            [0x81, 0x82, 0x83, 0x84, 0x85, 0x80, 0x80]
        );
    }

    #[test]
    fn unrecognized_module_does_not_change_page() {
        let err = capture(
            |reg, buf| {
                if reg == PAGE_SELECT {
                    buf[0] = MAIN_PAGE;
                }
                Ok(())
            },
            |_| panic!("selector write before confirmed signature"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("signature mismatch"));
    }

    #[test]
    fn restores_selector_after_io_failure_and_reports_restore_failure() {
        for fail_restore in [false, true] {
            let page = Cell::new(MAIN_PAGE);
            let err = capture(
                |reg, buf| match reg {
                    PAGE_SELECT => {
                        buf[0] = page.get();
                        Ok(())
                    }
                    SIGNATURE_REGISTER => {
                        buf.copy_from_slice(b"UX3326S");
                        Ok(())
                    }
                    _ => Err(io::Error::other("mock read failed")),
                },
                |value| {
                    if fail_restore && value == MAIN_PAGE {
                        return Err(io::Error::other("mock restore failed"));
                    }
                    page.set(value);
                    Ok(())
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("mock read failed"));
            assert_eq!(
                err.to_string().contains("mock restore failed"),
                fail_restore
            );
            assert_eq!(page.get(), if fail_restore { 0x81 } else { MAIN_PAGE });
        }
    }
}

fn capture(
    mut read: impl FnMut(u8, &mut [u8]) -> io::Result<()>,
    mut select: impl FnMut(u8) -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    fn check_page(
        read: &mut impl FnMut(u8, &mut [u8]) -> io::Result<()>,
        page: u8,
    ) -> io::Result<()> {
        let mut selected = [0];
        read(PAGE_SELECT, &mut selected)?;
        if selected != [page] {
            return Err(io::Error::other(format!(
                "page selector is not {page:#04x}"
            )));
        }
        Ok(())
    }

    // Confirm identity before issuing any selector write.
    check_page(&mut read, MAIN_PAGE)?;
    let mut signature = [0; 7];
    read(SIGNATURE_REGISTER, &mut signature)?;
    if &signature != b"UX3326S" {
        return Err(io::Error::other("UX3326S signature mismatch"));
    }
    let result = (|| {
        let mut data = Vec::new();
        for (page, register, len) in UX3326S_READBACK_RANGES {
            select(page)?;
            check_page(&mut read, page)?;
            let start = data.len();
            data.resize(start + len, 0);
            read(register, &mut data[start..])?;
        }
        Ok(data)
    })();
    let restore = select(MAIN_PAGE).and_then(|()| check_page(&mut read, MAIN_PAGE));
    match (result, restore) {
        (outcome, Ok(())) => outcome,
        (Ok(_), Err(err)) => Err(io::Error::other(format!("restore page selector: {err}"))),
        (Err(err), Err(restore)) => Err(io::Error::other(format!(
            "capture: {err}; restore page selector: {restore}"
        ))),
    }
}
