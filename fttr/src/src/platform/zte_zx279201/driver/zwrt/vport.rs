// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ZWRT aggregate `fttr0` business-port lifecycle.
//!
//! Unlike the own UAPI backend, ZWRT uses one shared `fttr0` NNI and the
//! kernel's ONU mask/FDB. No per-ONU VLAN interface or synthetic outer VID is
//! created; `fttr_onu_mask` grants/revokes forwarding and `fttr_flush_onu`
//! clears native FDB entries on retirement.

use crate::platform::zte_zx279201::{
    driver::{Downstream, RetireCompletion},
    ONU_COUNT,
};
use std::{
    fs,
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

const NNI: &str = "fttr0";
const NNI_SYSFS: &str = "/sys/class/net/fttr0";
const NNI_DEVICE: &str = "/sys/class/net/fttr0/device";
const CARRIER_TIMEOUT: Duration = Duration::from_secs(2);
// ZWRT's `fttr_flush_onu` synchronously drops software FDB rows and enqueues
// millisecond-scale hardware ZCAM GC on a workqueue. Hold the retired ONU-ID
// out of reuse for a short bounded window instead of permanently quarantining it.
const RETIRE_COOLDOWN: Duration = Duration::from_secs(3);

struct AggregateState {
    mask: u32,
}

struct ZwrtDownstream {
    state: Mutex<AggregateState>,
}

fn attr_path(name: &str) -> PathBuf {
    Path::new(NNI_DEVICE).join(name)
}

fn write_attr(name: &str, value: &str) -> io::Result<()> {
    let path = attr_path(name);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut file| file.write_all(value.as_bytes()))
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot write {}: {error}", path.display()),
            )
        })
}

fn write_mask(mask: u32) -> io::Result<()> {
    write_attr("fttr_onu_mask", &format!("0x{mask:08x}\n"))
}

fn flush_onu(onu_id: Option<u8>) -> io::Result<()> {
    // The NNP ABI acknowledges submission, not hardware FDB completion.
    let value = onu_id.map_or_else(|| "all\n".to_owned(), |id| format!("{id}\n"));
    write_attr("fttr_flush_onu", &value)
}

fn set_legacy_forwarding(enabled: bool) -> io::Result<()> {
    // Legacy UNI56 exports a gate; newer NNP has no such attribute.
    match write_attr("fttr_enable", if enabled { "1\n" } else { "0\n" }) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn set_link_up(interface: &str) -> io::Result<()> {
    // SAFETY: ordinary AF_INET datagram socket.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    let name = interface.as_bytes();
    if name.len() >= ifr.ifr_name.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "interface name too long",
        ));
    }
    for (slot, byte) in ifr.ifr_name.iter_mut().zip(name) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: valid ifreq buffer.
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::SIOCGIFFLAGS as libc::Ioctl, &mut ifr) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = unsafe { ifr.ifr_ifru.ifru_flags };
    if flags & libc::IFF_UP as libc::c_short == 0 {
        ifr.ifr_ifru.ifru_flags = flags | libc::IFF_UP as libc::c_short;
        // SAFETY: valid ifreq buffer with updated flags.
        if unsafe { libc::ioctl(fd.as_raw_fd(), libc::SIOCSIFFLAGS as libc::Ioctl, &ifr) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn wait_carrier(stopping: &AtomicBool) -> io::Result<()> {
    let deadline = Instant::now() + CARRIER_TIMEOUT;
    loop {
        if stopping.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "ZWRT NNI bring-up interrupted",
            ));
        }
        if fs::read_to_string(Path::new("/sys/class/net/fttr0/carrier"))
            .is_ok_and(|carrier| carrier.trim() == "1")
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            // Match the shared VPORT behavior: an unpeered companion link
            // does not abort PON bring-up.
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

impl ZwrtDownstream {
    fn new() -> Self {
        Self {
            state: Mutex::new(AggregateState { mask: 0 }),
        }
    }

    fn clear_all(&self) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("ZWRT datapath mask lock poisoned"))?;
        // Revoke the explicit mask before requesting an FDB purge. Newer NNP
        // kernels enqueue the purge; the store does not acknowledge hardware
        // completion. The runtime also tears down the ONU's GEM in hardware.
        if !self.nni_present() {
            state.mask = 0;
            return Ok(());
        }
        let mask = write_mask(0);
        if mask.is_ok() {
            state.mask = 0;
        }
        let gate = set_legacy_forwarding(false);
        let flush = flush_onu(None);
        mask.and(gate).and(flush)
    }
}

impl Downstream for ZwrtDownstream {
    fn nni_present(&self) -> bool {
        Path::new(NNI_SYSFS).is_dir()
            && attr_path("fttr_onu_mask").is_file()
            && attr_path("fttr_flush_onu").is_file()
    }

    fn nni_name(&self) -> &'static str {
        NNI
    }

    fn bring_nni_up(&self, stopping: &AtomicBool) -> io::Result<()> {
        if !self.nni_present() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "ZWRT fttr0 aggregate interface is missing",
            ));
        }
        set_link_up(NNI)?;
        wait_carrier(stopping)
    }

    fn is_owned_port(&self, iface: &str, onu_id: u8) -> bool {
        if iface != NNI || onu_id >= ONU_COUNT as u8 {
            return false;
        }
        self.state
            .lock()
            .ok()
            .is_some_and(|state| state.mask & (1u32 << onu_id) != 0)
    }

    fn set_port_up(&self, onu_id: u8, up: bool) -> io::Result<()> {
        if onu_id >= ONU_COUNT as u8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("ZWRT ONU-ID {onu_id} out of range"),
            ));
        }
        if !self.nni_present() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "ZWRT fttr0 datapath is missing",
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("ZWRT datapath mask lock poisoned"))?;
        let bit = 1u32 << onu_id;
        let next = if up {
            set_legacy_forwarding(true)?;
            state.mask | bit
        } else {
            state.mask & !bit
        };
        write_mask(next)?;
        state.mask = next;
        if !up {
            flush_onu(Some(onu_id))?;
        }
        Ok(())
    }

    fn bring_all_ports_down(&self) -> io::Result<()> {
        self.clear_all()
    }

    fn remove_ports(&self) -> io::Result<()> {
        self.clear_all()
    }

    fn gem_vid(&self, _onu_id: u8) -> u16 {
        // The ZWRT aggregate path does not add an outer service VLAN.
        0
    }

    fn aggregate_interface(&self) -> Option<&'static str> {
        self.nni_present().then_some(NNI)
    }

    fn retire_port(&self, onu_id: u8) -> io::Result<RetireCompletion> {
        let was_active = self.is_owned_port(NNI, onu_id);
        if was_active || self.nni_present() {
            self.set_port_up(onu_id, false)?;
        }
        Ok(if was_active {
            RetireCompletion::Cooldown(RETIRE_COOLDOWN)
        } else {
            RetireCompletion::Confirmed
        })
    }
}

pub(super) fn downstream() -> &'static dyn Downstream {
    static DOWNSTREAM: OnceLock<ZwrtDownstream> = OnceLock::new();
    DOWNSTREAM.get_or_init(ZwrtDownstream::new)
}

pub(super) fn verify_downstream_port(iface: &str, port_number: u8) -> bool {
    iface == NNI && port_number == 0 && downstream().nni_present()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zwrt_has_no_outer_service_vlan_and_exposes_aggregate_only() {
        let downstream = ZwrtDownstream::new();
        assert_eq!(downstream.gem_vid(0), 0);
        assert!(!downstream.is_owned_port("fttr0", 0));
        assert!(!downstream.is_owned_port("fttr1", 0));
        assert!(!downstream.is_owned_port("fttr0", 16));
    }
}
