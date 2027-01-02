// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Shared `/dev/zx279201` ioctl wrapper, read-only UX3326 I2C helper, and
//! offline fail-closed diagnostics for the ZTE ZX279201 platform.
//!
//! Used by both `fttrd` (`platform::zte_zx279201`) and `fttrctl`
//! (`optical shutdown-offline` and read-only diagnostics).
#![cfg_attr(
    not(feature = "platform-zte-zx279201"),
    allow(dead_code, unused_imports)
)]

use crate::diagnostics::PlatformDiagnostics;
use std::{
    fs::{File, OpenOptions},
    io,
    os::fd::AsRawFd,
    path::Path,
    sync::{Mutex, TryLockError},
    time::Duration,
};

pub const DEVICE_PATH: &str = "/dev/zx279201";
pub const ADDR_MASK: u32 = 0x01FF_FFFF;
pub const UAPI_VERSION: u32 = 4;

pub const TPID_OMCI: u16 = crate::platform::zx279201::TPID_OMCI;
pub const TPID_ETH: u16 = 0x0702;
pub const TPID_2P5: u16 = 0x0703;
pub const TPID_LB: u16 = 0x0704;

pub const FLAG_TRANSPORT_READY: u32 = 1 << 0;
pub const FLAG_DATAPATH_READY: u32 = 1 << 1;

pub const MAX_FRAME_LEN: usize = 2000;

pub const I2C_BUS_PATH: &str = "/dev/i2c-1";
pub const UX3326_ADDR: u16 = 0x60;

// Minimal register subset needed for safe offline TX/DBA disarm.
const REG_OPT_TX_DIS: u32 = 0x0000_4400;
const REG_DTX_TX_CFG: u32 = 0x0003_0400;
const REG_DBA_CBAC: u32 = 0x0003_0a44;
const DTX_BIT_PONDIS_SOFT: u32 = 1 << 0;
const DTX_BIT_TXEN: u32 = 1 << 1;
const DBA_CBAC_CBAE: u32 = 1 << 0;
const DBA_CBAC_SWOVR: u32 = 1 << 8;

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;
const IOC_MAGIC: u32 = b'z' as u32;

const fn ioc(dir: u32, nr: u32, size: usize) -> libc::Ioctl {
    ((dir << IOC_DIRSHIFT)
        | (IOC_MAGIC << IOC_TYPESHIFT)
        | (nr << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)) as libc::Ioctl
}

const IOC_GET_INFO: libc::Ioctl = ioc(IOC_READ, 0x01, std::mem::size_of::<Info>());
const IOC_REG_READ: libc::Ioctl = ioc(IOC_READ | IOC_WRITE, 0x02, std::mem::size_of::<RegIo>());
const IOC_REG_WRITE: libc::Ioctl = ioc(IOC_WRITE, 0x03, std::mem::size_of::<RegIo>());
const IOC_GET_STATS: libc::Ioctl = ioc(IOC_READ, 0x04, std::mem::size_of::<Stats>());
const IOC_TX_FRAME: libc::Ioctl = ioc(IOC_WRITE, 0x05, std::mem::size_of::<Frame>());
const IOC_RX_FRAME: libc::Ioctl = ioc(IOC_READ, 0x06, std::mem::size_of::<Frame>());
const IOC_CLAIM: libc::Ioctl = ioc(0, 0x07, 0);
const IOC_FLUSH_GEM: libc::Ioctl = ioc(IOC_WRITE, 0x08, std::mem::size_of::<u16>());

const I2C_M_RD: u16 = 0x0001;
const I2C_RDWR: libc::Ioctl = 0x0707;

#[repr(C)]
struct I2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct I2cRdwrIoctlData {
    msgs: *mut I2cMsg,
    nmsgs: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Info {
    pub version: u32,
    pub flags: u32,
    pub addr_mask: u32,
    pub rx_queued: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub rx_frames: u64,
    pub rx_drops: u64,
    pub tx_frames: u64,
    pub tx_errors: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RegIo {
    pub addr: u32,
    pub value: u32,
}

#[repr(C)]
#[derive(Clone, Debug)]
pub struct Frame {
    pub tpid: u16,
    pub tag: u16,
    pub len: u32,
    pub data: [u8; MAX_FRAME_LEN],
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            tpid: 0,
            tag: 0,
            len: 0,
            data: [0; MAX_FRAME_LEN],
        }
    }
}

pub struct Zx279201 {
    file: File,
    transaction: Mutex<()>,
}

impl Zx279201 {
    pub fn open() -> io::Result<Self> {
        Self::open_path(DEVICE_PATH)
    }

    pub fn open_readonly() -> io::Result<Self> {
        Ok(Self {
            file: OpenOptions::new().read(true).open(DEVICE_PATH)?,
            transaction: Mutex::new(()),
        })
    }

    pub fn open_path(path: &str) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self {
            file,
            transaction: Mutex::new(()),
        })
    }

    /// Claim this file description until its last reference is closed.
    pub fn claim(&self) -> io::Result<()> {
        // SAFETY: _IO command with no argument.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_CLAIM, 0) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Synchronously purge hardware-offloaded flows referencing this GEM.
    /// Returns an error if the datapath is unbound or hardware invalidation fails.
    pub fn flush_gem(&self, gem_id: u16) -> io::Result<()> {
        // SAFETY: the ioctl consumes a pointer to a single u16.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_FLUSH_GEM, &gem_id) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Serialize cooperating userspace transactions, including on a shared fd.
    /// Raw register ioctl callers are not covered by this advisory lock.
    pub fn with_register_transaction<T>(
        &self,
        run: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let _thread = self.transaction.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "ZX201 register transaction in use",
            ),
            TryLockError::Poisoned(_) => io::Error::other("ZX201 register transaction poisoned"),
        })?;
        self.file.try_lock().map_err(io::Error::from)?;
        struct Unlock<'a>(&'a File);
        impl Drop for Unlock<'_> {
            fn drop(&mut self) {
                let _ = self.0.unlock();
            }
        }
        let _file = Unlock(&self.file);
        run()
    }

    pub fn info(&self) -> io::Result<Info> {
        let mut info = Info::default();
        // SAFETY: `info` matches `struct zx279201_info` and lives across the ioctl call.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_GET_INFO, &mut info) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    pub fn stats(&self) -> io::Result<Stats> {
        let mut stats = Stats::default();
        // SAFETY: `stats` matches `struct zx279201_stats` and lives across the ioctl call.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_GET_STATS, &mut stats) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(stats)
    }

    pub fn reg_read(&self, addr: u32) -> io::Result<u32> {
        if addr & !ADDR_MASK != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zx279201 address exceeds 25-bit mask",
            ));
        }
        let mut req = RegIo { addr, value: 0 };
        // SAFETY: `req` matches `struct zx279201_reg_io` and lives across the ioctl call.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_REG_READ, &mut req) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(req.value)
    }

    pub fn reg_write(&self, addr: u32, value: u32) -> io::Result<()> {
        if addr & !ADDR_MASK != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zx279201 address exceeds 25-bit mask",
            ));
        }
        let req = RegIo { addr, value };
        // SAFETY: `req` matches `struct zx279201_reg_io` and lives across the ioctl call.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_REG_WRITE, &req) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn tx_frame(&self, tpid: u16, tag: u16, payload: &[u8]) -> io::Result<()> {
        if payload.len() < 14 || payload.len() > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zx279201 frame length out of bounds",
            ));
        }
        let mut req = Box::new(Frame::default());
        req.tpid = tpid;
        req.tag = tag;
        req.len = payload.len() as u32;
        req.data[..payload.len()].copy_from_slice(payload);
        // SAFETY: `req` matches `struct zx279201_frame` and lives across the ioctl call.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_TX_FRAME, req.as_ref()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn rx_frame(&self) -> io::Result<Option<(u16, u16, Vec<u8>)>> {
        let mut resp = Box::new(Frame::default());
        // SAFETY: `resp` matches `struct zx279201_frame` and lives across the ioctl call.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_RX_FRAME, resp.as_mut()) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EAGAIN) {
                return Ok(None);
            }
            return Err(err);
        }
        let len = (resp.len as usize).min(MAX_FRAME_LEN);
        Ok(Some((resp.tpid, resp.tag, resp.data[..len].to_vec())))
    }

    pub fn poll_rx_readable(&self, timeout: Duration) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: `pfd` is initialized and valid for the duration of `poll`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return Ok(false);
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(false);
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ZX279201 RX device disconnected",
            ));
        }
        Ok(pfd.revents & libc::POLLIN != 0)
    }
}

/// Hardware I2C FIFO depth (`ZX_I2C_FIFO_SIZE = 32`); single reads past 32 bytes return zeros.
pub const UX3326_I2C_READ_CHUNK: usize = 32;

/// Read `len` consecutive bytes starting at `reg` from downlink UX3326 over I2C,
/// chunked at 32 bytes per `I2C_RDWR` transfer to match hardware FIFO depth.
pub fn ux3326_read_regs_at(bus_path: &str, addr: u16, reg: u8, buf: &mut [u8]) -> io::Result<()> {
    if buf.is_empty() || buf.len() > u16::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid UX3326 read length",
        ));
    }

    let file = OpenOptions::new().read(true).write(true).open(bus_path)?;
    let mut offset = 0usize;
    while offset < buf.len() {
        let cur_reg = reg.wrapping_add(offset as u8);
        let chunk_len = (buf.len() - offset).min(UX3326_I2C_READ_CHUNK);
        let mut reg_byte = [cur_reg];
        let mut msgs = [
            I2cMsg {
                addr,
                flags: 0,
                len: 1,
                buf: reg_byte.as_mut_ptr(),
            },
            I2cMsg {
                addr,
                flags: I2C_M_RD,
                len: chunk_len as u16,
                buf: buf[offset..offset + chunk_len].as_mut_ptr(),
            },
        ];
        let mut data = I2cRdwrIoctlData {
            msgs: msgs.as_mut_ptr(),
            nmsgs: msgs.len() as u32,
        };

        // SAFETY: `msgs`, `reg_byte`, `buf`, and `data` remain valid for the duration of the ioctl.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), I2C_RDWR, &mut data) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if rc as usize != msgs.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("short I2C_RDWR transfer: {rc}"),
            ));
        }
        offset += chunk_len;
    }
    Ok(())
}

/// Write a single byte register to downlink UX3326 over I2C (`[reg, value]`).
pub fn ux3326_write_reg_at(bus_path: &str, addr: u16, reg: u8, value: u8) -> io::Result<()> {
    let file = OpenOptions::new().read(true).write(true).open(bus_path)?;
    let mut payload = [reg, value];
    let mut msg = I2cMsg {
        addr,
        flags: 0,
        len: payload.len() as u16,
        buf: payload.as_mut_ptr(),
    };
    let mut data = I2cRdwrIoctlData {
        msgs: &mut msg,
        nmsgs: 1,
    };

    // SAFETY: `msg`, `payload`, and `data` remain valid for the duration of the ioctl.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), I2C_RDWR, &mut data) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if rc != 1 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("short I2C_RDWR write transfer: {rc}"),
        ));
    }
    Ok(())
}

/// Pure transition helper for offline fail-closed shutdown (unit-testable).
pub fn offline_disarm_values(dba_cbac: u32, opt_tx_dis: u32, dtx_tx_cfg: u32) -> (u32, u32, u32) {
    (
        dba_cbac & !(DBA_CBAC_CBAE | DBA_CBAC_SWOVR),
        opt_tx_dis | 1,
        (dtx_tx_cfg & !DTX_BIT_TXEN) | DTX_BIT_PONDIS_SOFT,
    )
}

/// Offline ZX279201 diagnostics: strictly read-only except `set_optical_tx_enable(false)`.
/// Disarming clears stale `dba_cbac.CBAE` left behind by an unclean process kill.
#[derive(Clone, Copy, Debug, Default)]
pub struct ZteOffline;

#[cfg(feature = "platform-zte-zx279201")]
impl PlatformDiagnostics for ZteOffline {
    fn read_fpga_reg(&self, address: u32) -> io::Result<u32> {
        Zx279201::open_readonly()?.reg_read(address)
    }

    fn read_bosa_reg(&self, address: u32) -> io::Result<u32> {
        let reg = u8::try_from(address).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "UX3326 register offset exceeds u8",
            )
        })?;
        let mut buf = [0u8; 1];
        let endpoint = crate::platform::zx279201::optical_endpoint()?;
        ux3326_read_regs_at(&endpoint.bus, endpoint.address, reg, &mut buf)?;
        Ok(u32::from(buf[0]))
    }

    fn firmware_status(&self) -> String {
        match Zx279201::open_readonly().and_then(|dev| dev.info()) {
            Ok(info)
                if info.flags & (FLAG_TRANSPORT_READY | FLAG_DATAPATH_READY)
                    == (FLAG_TRANSPORT_READY | FLAG_DATAPATH_READY) =>
            {
                "ready".into()
            }
            Ok(info) if info.flags & FLAG_TRANSPORT_READY != 0 => "transport-only".into(),
            Ok(_) => "not-ready".into(),
            Err(_) => "unavailable".into(),
        }
    }

    fn set_optical_tx_enable(&self, enabled: bool) -> io::Result<()> {
        if enabled {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "offline optical TX enable is disabled on ZX279201",
            ));
        }
        let dev = Zx279201::open()?;
        let info = dev.info()?;
        if info.version != UAPI_VERSION || (info.flags & FLAG_TRANSPORT_READY) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "zx279201 transport unavailable for offline shutdown (version={}, flags=0x{:x})",
                    info.version, info.flags
                ),
            ));
        }
        dev.with_register_transaction(|| {
            dev.claim()?;
            let cbac = dev.reg_read(REG_DBA_CBAC)?;
            let tx_dis = dev.reg_read(REG_OPT_TX_DIS)?;
            let dtx = dev.reg_read(REG_DTX_TX_CFG)?;
            let (next_cbac, next_tx_dis, next_dtx) = offline_disarm_values(cbac, tx_dis, dtx);
            let mut errors = Vec::new();
            if next_cbac != cbac {
                if let Err(err) = dev.reg_write(REG_DBA_CBAC, next_cbac) {
                    errors.push(format!("dba_cbac: {err}"));
                }
            }
            if let Err(err) = dev.reg_write(REG_OPT_TX_DIS, next_tx_dis) {
                errors.push(format!("opt_tx_dis: {err}"));
            }
            if let Err(err) = dev.reg_write(REG_DTX_TX_CFG, next_dtx) {
                errors.push(format!("dtx_tx_cfg: {err}"));
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(io::Error::other(errors.join("; ")))
            }
        })
    }

    fn get_optical_tx_enable(&self) -> io::Result<bool> {
        let dev = Zx279201::open_readonly()?;
        let tx_dis = dev.reg_read(REG_OPT_TX_DIS)?;
        let dtx = dev.reg_read(REG_DTX_TX_CFG)?;
        Ok((tx_dis & 1) == 0 && (dtx & DTX_BIT_TXEN) != 0 && (dtx & DTX_BIT_PONDIS_SOFT) == 0)
    }

    fn validate_register_access(
        &self,
        _space: crate::diagnostics::RegisterSpace,
        _address: u32,
        _row: u32,
        _words: usize,
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "zte-zx279201 offline register session is unavailable",
        ))
    }

    fn open_registers(
        &self,
        _endpoint: &Path,
    ) -> io::Result<Box<dyn crate::diagnostics::RegisterSession>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "zte-zx279201 offline register session is unavailable",
        ))
    }
}

#[cfg(feature = "platform-zte-zx279201")]
pub fn ux3326_bus() -> io::Result<String> {
    Ok(crate::platform::zx279201::optical_endpoint()?.bus.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "platform-zte-zx279201")]
    #[test]
    fn offline_disarm_clears_stale_dba_and_forces_laser_off() {
        let (cbac, tx_dis, dtx) = offline_disarm_values(0x0001_0101, 0x0000_0000, 0x0000_0026);
        assert_eq!(cbac, 0x0001_0000);
        assert_eq!(tx_dis, 0x0000_0001);
        assert_eq!(dtx, 0x0000_0025);
        assert!(ZteOffline.set_optical_tx_enable(true).is_err());
        assert!(ZteOffline.write_bosa_reg(0, 0).is_err());
        assert!(ZteOffline.write_fpga_reg(0, 0).is_err());
    }

    #[test]
    fn uapi_struct_layout_and_ioctl_numbers_match_c_header() {
        use std::mem::{offset_of, size_of};

        assert_eq!(size_of::<Info>(), 16);
        assert_eq!(offset_of!(Info, version), 0);
        assert_eq!(offset_of!(Info, flags), 4);
        assert_eq!(offset_of!(Info, addr_mask), 8);
        assert_eq!(offset_of!(Info, rx_queued), 12);

        assert_eq!(size_of::<Stats>(), 32);
        assert_eq!(offset_of!(Stats, rx_frames), 0);
        assert_eq!(offset_of!(Stats, rx_drops), 8);
        assert_eq!(offset_of!(Stats, tx_frames), 16);
        assert_eq!(offset_of!(Stats, tx_errors), 24);

        assert_eq!(size_of::<RegIo>(), 8);
        assert_eq!(offset_of!(RegIo, addr), 0);
        assert_eq!(offset_of!(RegIo, value), 4);

        assert_eq!(size_of::<Frame>(), 2008);
        assert_eq!(offset_of!(Frame, tpid), 0);
        assert_eq!(offset_of!(Frame, tag), 2);
        assert_eq!(offset_of!(Frame, len), 4);
        assert_eq!(offset_of!(Frame, data), 8);

        assert_eq!(IOC_GET_INFO as u32, 0x8010_7A01);
        assert_eq!(IOC_REG_READ as u32, 0xC008_7A02);
        assert_eq!(IOC_REG_WRITE as u32, 0x4008_7A03);
        assert_eq!(IOC_GET_STATS as u32, 0x8020_7A04);
        assert_eq!(IOC_TX_FRAME as u32, 0x47D8_7A05);
        assert_eq!(IOC_RX_FRAME as u32, 0x87D8_7A06);
        assert_eq!(IOC_CLAIM as u32, 0x0000_7A07);
        assert_eq!(IOC_FLUSH_GEM as u32, 0x4002_7A08);
    }
}
