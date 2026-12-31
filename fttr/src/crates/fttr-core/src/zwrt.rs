// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ZWRT native ZX279201 `/dev/peripheral` MFD ABI.
//!
//! This crate module owns the raw kernel ABI: 16-byte register requests, the
//! kernel register whitelist, and the exclusive laser-lease ioctl. It does not
//! decide which registers form a valid OLT bring-up; that policy lives in the
//! backend driver.

use std::{
    fs::{File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const DEVICE_PATH: &str = "/dev/peripheral";

/// Kernel MFD peripheral ioctl commands. The reads/writes use fixed legacy
/// command numbers; the laser lease uses `_IOWR('z', 0x37, 16-byte request)`.
pub const IOC_READ: libc::Ioctl = 0x35;
pub const IOC_WRITE: libc::Ioctl = 0x36;
pub const IOC_LASER_LEASE: libc::Ioctl = 0xC010_7A37u32 as libc::Ioctl;

pub const REGISTER_MASK: u32 = 0x01FF_FFFF;
pub const ADDRESS_READ_HIGH_BITS_MASK: u32 = 0x40;

pub const REG_TOP: u32 = 0x0000;
pub const REG_GPIO_OUT: u32 = 0x0038;
pub const REG_GPIO_IN: u32 = 0x003C;
pub const REG_CHIP_ID: u32 = 0x004C;
pub const REG_PON_SERDES_RATE: u32 = 0x06004C;
pub const REG_PON_SERDES_PLL: u32 = 0x0600D0;
pub const REG_MINIOLT_TX_DIS: u32 = 0x004400;
pub const REG_INNER_LINK: u32 = 0x0B0021;
/// UX3326 `RST_N` output controlled through the GPIO output latch.
pub const GPIO_UX3326_RST_N_BIT: u32 = 1 << 6;
/// Kernel-side `laser_guard` / mini-olt status register.
pub const REG_MINIOLT_STATUS: u32 = 0x0B0035;

/// 16-byte request shared with the ZWRT `zx201_miniolt_request` and
/// `zx201_kreq` definitions.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeripheralRequest {
    pub bus: u8,
    pub mode: u8,
    pub address: [u8; 4],
    pub data: [u8; 4],
    pub reserved: [u8; 2],
    pub result: u32,
}

impl PeripheralRequest {
    pub fn encode_read(register: u32) -> io::Result<Self> {
        let address = checked_address(register)?;
        let mut request = Self::default();
        request.address = (address << 7).to_be_bytes();
        Ok(request)
    }

    pub fn encode_write(register: u32, value: u32) -> io::Result<Self> {
        let address = checked_address(register)?;
        let mut request = Self::default();
        request.address = ((address << 7) | ADDRESS_READ_HIGH_BITS_MASK).to_be_bytes();
        request.data = value.to_be_bytes();
        Ok(request)
    }

    /// Encode an exclusive laser lease in milliseconds. `0` cancels the lease.
    pub fn encode_laser_lease(ms: u32) -> Self {
        let mut request = Self::default();
        request.data = ms.to_be_bytes();
        request
    }

    pub const fn result_le(&self) -> u32 {
        u32::from_le(self.result)
    }
}

fn checked_address(register: u32) -> io::Result<u32> {
    if register > REGISTER_MASK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("ZWRT ZX279201 register {register:#x} exceeds 25-bit mask"),
        ));
    }
    Ok(register)
}

/// Evidence collected by the read-only probe. No write or lease ioctl is issued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ZwrtProbeEvidence {
    pub chip_id: u32,
    pub top: u32,
    pub gpio_out: u32,
    pub pon_serdes_pll: u32,
    pub chip_id_repeat: u32,
    pub pon_serdes_pll_repeat: u32,
}

impl ZwrtProbeEvidence {
    pub fn validate(self) -> io::Result<()> {
        if self.chip_id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ZWRT ZX279201 peripheral returned a zero chip ID",
            ));
        }
        if self.chip_id != self.chip_id_repeat {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ZWRT ZX279201 chip ID changed across reads: {:#x} -> {:#x}",
                    self.chip_id, self.chip_id_repeat
                ),
            ));
        }
        if self.pon_serdes_pll != self.pon_serdes_pll_repeat {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ZWRT ZX279201 SerDes PLL read path unstable: {:#x} -> {:#x}",
                    self.pon_serdes_pll, self.pon_serdes_pll_repeat
                ),
            ));
        }
        Ok(())
    }
}

/// Strictly read-only `/dev/peripheral` reader. It intentionally exposes no
/// write/lease method in P2.
#[derive(Debug)]
pub struct PeripheralReader {
    file: File,
    path: PathBuf,
}

impl PeripheralReader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|error| map_ioctl_error(path, error))?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn read_reg(&self, register: u32) -> io::Result<u32> {
        if !is_allowed_probe_read(register) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("ZWRT read-only probe refuses register {register:#x}"),
            ));
        }
        let mut request = PeripheralRequest::encode_read(register)?;
        // SAFETY: `request` is a 16-byte `zx201_miniolt_request` compatible value
        // that stays alive across the ioctl call; the FD is read-only.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_READ, &mut request) };
        if rc < 0 {
            return Err(map_ioctl_error(&self.path, io::Error::last_os_error()));
        }
        Ok(request.result_le())
    }

    pub fn probe_read_only(&self) -> io::Result<ZwrtProbeEvidence> {
        let evidence = ZwrtProbeEvidence {
            chip_id: self.read_reg(REG_CHIP_ID)?,
            top: self.read_reg(REG_TOP)?,
            gpio_out: self.read_reg(REG_GPIO_OUT)?,
            pon_serdes_pll: self.read_reg(REG_PON_SERDES_PLL)?,
            chip_id_repeat: self.read_reg(REG_CHIP_ID)?,
            pon_serdes_pll_repeat: self.read_reg(REG_PON_SERDES_PLL)?,
        };
        evidence.validate()?;
        Ok(evidence)
    }
}

pub const fn is_allowed_probe_read(register: u32) -> bool {
    matches!(
        register,
        REG_TOP | REG_GPIO_OUT | REG_CHIP_ID | REG_PON_SERDES_PLL
    )
}

/// Registers the ZWRT kernel allows userspace to write (and therefore read).
pub const fn is_allowed_write(register: u32) -> bool {
    matches!(register, 0..=0x0a)
        || register == REG_GPIO_OUT
        || register == REG_MINIOLT_TX_DIS
        || (register >= 0x030000 && register <= 0x030fff)
        || (register >= 0x040000 && register <= 0x041fff)
        || (register >= 0x440000 && register <= 0x441fff)
        || (register >= 0x050000 && register <= 0x050fff)
        || register == REG_MINIOLT_STATUS
}

/// Register read whitelist accepted by the ZWRT `/dev/peripheral` kernel driver.
pub const fn is_allowed_read(register: u32) -> bool {
    is_allowed_write(register)
        || register == REG_GPIO_IN
        || register == REG_CHIP_ID
        || (register >= 0x060000 && register <= 0x060134)
        || register == REG_INNER_LINK
        || register == 0x090000
        || register == 0x090001
        || register == 0x090009
}

/// Full read/write `/dev/peripheral` handle used by the ZWRT runtime backend.
///
/// The kernel enforces register whitelists and `CAP_SYS_RAWIO`; this wrapper
/// checks the same whitelist locally so a policy bug fails before the ioctl.
#[derive(Debug)]
pub struct PeripheralDevice {
    file: File,
    path: PathBuf,
}

impl PeripheralDevice {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|error| map_ioctl_error(path, error))?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_reg(&self, register: u32) -> io::Result<u32> {
        if !is_allowed_read(register) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("ZWRT kernel read whitelist refuses register {register:#07x}"),
            ));
        }
        let mut request = PeripheralRequest::encode_read(register)?;
        // SAFETY: `request` is a 16-byte kernel ABI value that stays alive
        // across the ioctl; the fd owns a valid open file description.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_READ, &mut request) };
        if rc < 0 {
            return Err(map_ioctl_error(&self.path, io::Error::last_os_error()));
        }
        Ok(request.result_le())
    }

    pub fn write_reg(&self, register: u32, value: u32) -> io::Result<()> {
        if !is_allowed_write(register) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("ZWRT kernel write whitelist refuses register {register:#07x}"),
            ));
        }
        let mut request = PeripheralRequest::encode_write(register, value)?;
        // SAFETY: see `read_reg`; the kernel copies the request and updates no
        // memory beyond the 16-byte request.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_WRITE, &mut request) };
        if rc < 0 {
            return Err(map_ioctl_error(&self.path, io::Error::last_os_error()));
        }
        Ok(())
    }

    /// Arm or cancel (`ms == 0`) the kernel laser lease. Returns the actual
    /// lease duration reported by the kernel, in milliseconds.
    pub fn arm_laser_lease(&self, ms: u32) -> io::Result<u32> {
        let mut request = PeripheralRequest::encode_laser_lease(ms);
        // SAFETY: `request` matches `struct zx201_kreq` (16 bytes).
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_LASER_LEASE, &mut request) };
        if rc < 0 {
            return Err(map_ioctl_error(&self.path, io::Error::last_os_error()));
        }
        Ok(request.result_le())
    }

    pub fn release_laser_lease(&self) -> io::Result<()> {
        self.arm_laser_lease(0).map(|_| ())
    }
}

fn map_ioctl_error(path: &Path, error: io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(libc::ENOTTY) => io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} is not a compatible ZX279201 /dev/peripheral ABI: {error}",
                path.display()
            ),
        ),
        Some(libc::EACCES) | Some(libc::EPERM) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} permission denied: {error}", path.display()),
        ),
        Some(libc::EBUSY) => io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "{} is held by a native ZWRT service: {error}",
                path.display()
            ),
        ),
        Some(libc::ETIMEDOUT) => io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "{} laser lease expired and the kernel forced the laser off: {error}",
                path.display()
            ),
        ),
        Some(libc::ENETDOWN) => io::Error::new(
            io::ErrorKind::NotConnected,
            format!("{} PON SerDes power is not ready: {error}", path.display()),
        ),
        Some(libc::ENODEV) => io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} ZX279201 peripheral is not available: {error}",
                path.display()
            ),
        ),
        _ => io::Error::new(
            error.kind(),
            format!("{} ioctl failed: {error}", path.display()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peripheral_request_layout_matches_zwrt_header() {
        use std::mem::{offset_of, size_of};

        assert_eq!(size_of::<PeripheralRequest>(), 16);
        assert_eq!(offset_of!(PeripheralRequest, bus), 0);
        assert_eq!(offset_of!(PeripheralRequest, mode), 1);
        assert_eq!(offset_of!(PeripheralRequest, address), 2);
        assert_eq!(offset_of!(PeripheralRequest, data), 6);
        assert_eq!(offset_of!(PeripheralRequest, reserved), 10);
        assert_eq!(offset_of!(PeripheralRequest, result), 12);
        assert_eq!(IOC_READ, 0x35);
        assert_eq!(IOC_WRITE, 0x36);
        assert_eq!(IOC_LASER_LEASE as u32, 0xC010_7A37);
    }

    #[test]
    fn register_requests_use_masked_shifted_big_endian_fields() {
        let read = PeripheralRequest::encode_read(REG_PON_SERDES_PLL).unwrap();
        assert_eq!(read.bus, 0);
        assert_eq!(read.mode, 0);
        assert_eq!(read.reserved, [0; 2]);
        assert_eq!(
            u32::from_be_bytes(read.address),
            (REG_PON_SERDES_PLL & REGISTER_MASK) << 7
        );
        assert_eq!(u32::from_be_bytes(read.data), 0);

        let write = PeripheralRequest::encode_write(REG_MINIOLT_TX_DIS, 0x1234_5678).unwrap();
        assert_eq!(
            u32::from_be_bytes(write.address),
            ((REG_MINIOLT_TX_DIS & REGISTER_MASK) << 7) | ADDRESS_READ_HIGH_BITS_MASK
        );
        assert_eq!(u32::from_be_bytes(write.data), 0x1234_5678);

        let mut request = read;
        request.result = 0x1122_3344u32.to_le();
        assert_eq!(request.result_le(), 0x1122_3344);

        assert_eq!(
            PeripheralRequest::encode_read(REGISTER_MASK + 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn probe_accepts_only_whitelisted_reads_and_fails_closed_on_missing_abi() {
        for register in [REG_TOP, REG_GPIO_OUT, REG_CHIP_ID, REG_PON_SERDES_PLL] {
            assert!(is_allowed_probe_read(register));
        }
        assert!(!is_allowed_probe_read(REG_MINIOLT_TX_DIS));

        let missing = PeripheralReader::open(Path::new(
            "/tmp/fttr-test-missing-zwrt-peripheral-does-not-exist",
        ))
        .unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        let reader = PeripheralReader::open(Path::new("/dev/null")).unwrap();
        let error = reader.read_reg(REG_CHIP_ID).unwrap_err();
        assert!(
            error.to_string().contains("/dev/null"),
            "custom device path missing from error: {error}"
        );
    }

    #[test]
    fn probe_evidence_fails_closed_on_unstable_or_zero_readback() {
        let stable = ZwrtProbeEvidence {
            chip_id: 0x2791_3300,
            top: 0,
            gpio_out: 0,
            pon_serdes_pll: 0x1234,
            chip_id_repeat: 0x2791_3300,
            pon_serdes_pll_repeat: 0x1234,
        };
        assert!(stable.validate().is_ok());

        assert_eq!(
            ZwrtProbeEvidence {
                chip_id_repeat: 0x2791_3301,
                ..stable
            }
            .validate()
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            ZwrtProbeEvidence {
                pon_serdes_pll_repeat: 0x1235,
                ..stable
            }
            .validate()
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            ZwrtProbeEvidence {
                chip_id: 0,
                chip_id_repeat: 0,
                ..stable
            }
            .validate()
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn kernel_whitelist_matches_mfd_driver() {
        assert!(is_allowed_write(0x000000));
        assert!(is_allowed_write(REG_GPIO_OUT));
        assert!(is_allowed_write(REG_MINIOLT_TX_DIS));
        assert!(is_allowed_write(0x030400));
        assert!(is_allowed_write(0x041005));
        assert!(is_allowed_write(0x440000));
        assert!(is_allowed_write(0x050414));
        assert!(is_allowed_write(REG_MINIOLT_STATUS));
        assert!(!is_allowed_write(REG_CHIP_ID));
        assert!(!is_allowed_write(REG_GPIO_IN));
        assert!(!is_allowed_write(0x0600d0));
        assert!(!is_allowed_write(REG_INNER_LINK));

        for register in [
            REG_CHIP_ID,
            REG_GPIO_IN,
            REG_PON_SERDES_RATE,
            REG_PON_SERDES_PLL,
            REG_INNER_LINK,
            0x090000,
            0x090001,
            0x090009,
        ] {
            assert!(is_allowed_read(register), "{register:#x} must be readable");
        }
        assert!(!is_allowed_read(0x090002));
        assert!(!is_allowed_read(0x060135));
    }

    #[test]
    fn laser_lease_request_uses_big_endian_ms_and_zero_control_fields() {
        let request = PeripheralRequest::encode_laser_lease(30_000);
        assert_eq!(request.bus, 0);
        assert_eq!(request.mode, 0);
        assert_eq!(request.address, [0; 4]);
        assert_eq!(u32::from_be_bytes(request.data), 30_000);
        assert_eq!(request.reserved, [0; 2]);
        let cancel = PeripheralRequest::encode_laser_lease(0);
        assert_eq!(u32::from_be_bytes(cancel.data), 0);
    }

    #[test]
    fn peripheral_device_checks_whitelist_and_maps_missing_abi() {
        let missing = PeripheralDevice::open(Path::new(
            "/tmp/fttr-test-missing-zwrt-device-does-not-exist",
        ))
        .unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        let device = PeripheralDevice::open(Path::new("/dev/null")).unwrap();
        let disallowed = device.read_reg(0x090002).unwrap_err();
        assert_eq!(disallowed.kind(), io::ErrorKind::PermissionDenied);
        let disallowed_write = device.write_reg(REG_CHIP_ID, 1).unwrap_err();
        assert_eq!(disallowed_write.kind(), io::ErrorKind::PermissionDenied);
        let bad_abi = device.read_reg(REG_CHIP_ID).unwrap_err();
        assert_eq!(bad_abi.kind(), io::ErrorKind::Unsupported);
        assert!(bad_abi.to_string().contains("/dev/null"));
        let bad_lease = device.arm_laser_lease(30_000).unwrap_err();
        assert_eq!(bad_lease.kind(), io::ErrorKind::Unsupported);
    }
}
