// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ZWRT native `/dev/peripheral` userspace backend.
//!
//! Implements the full control plane and aggregate business path over the
//! ZWRT kernel MFD node, laser lease, `mini-olt` baseline OMCI transport and
//! `fttr0` datapath sysfs. The strictly read-only probe remains available for
//! `fttr-zwrt-probe`; runtime admission uses `Board::detect()` and fails closed
//! when the native `zte-fttrd` service or another lease owner is active.

pub mod abi {
    pub use fttr_core::zwrt::*;
}

mod frame;
mod hardware;
mod probe;
pub mod profile;
pub mod resources;
mod rx;
mod vport;

use super::{Downstream, OpenedDriver};
use fttr_core::platform::zx279201::Board;
use std::{error::Error, fmt, io, path::Path};

#[derive(Debug)]
pub struct ZwrtProbeReport {
    pub board: Board,
    pub profile: &'static profile::ZwrtBoardProfile,
    pub evidence: fttr_core::zwrt::ZwrtProbeEvidence,
}

impl fmt::Display for ZwrtProbeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "board={} profile={} chip_id={:#010x} top={:#010x} gpio_out={:#010x} pon_serdes_pll={:#010x} (read-only)",
            self.board.name(),
            self.profile.name,
            self.evidence.chip_id,
            self.evidence.top,
            self.evidence.gpio_out,
            self.evidence.pon_serdes_pll
        )
    }
}

#[derive(Debug)]
struct ProbeError(String);

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for ProbeError {}

/// Strictly read-only probe entry used by `fttr-zwrt-probe`.
///
/// Sequence: board admission -> native service exclusion -> open read-only FD ->
/// whitelisted reads. Any failure returns before opening or writing hardware.
pub fn probe_read_only() -> Result<ZwrtProbeReport, Box<dyn Error>> {
    if cfg!(feature = "platform-zte-zx279201") {
        return Err(Box::new(ProbeError(
            "multiple ZX279201 driver backends compiled".into(),
        )));
    }
    let device = Path::new(fttr_core::zwrt::DEVICE_PATH);
    let proc_root = Path::new("/proc");
    let board = Board::detect_diagnostics().map_err(|error| ProbeError(error.to_string()))?;
    let profile = profile::admit(board).map_err(|error| ProbeError(error.to_string()))?;
    let service_active = probe::native_service_active(proc_root).map_err(|error| {
        ProbeError(format!(
            "cannot verify native service exclusion via {}: {error}",
            proc_root.display()
        ))
    })?;
    if service_active {
        return Err(Box::new(ProbeError(format!(
            "native ZWRT service `{}` ({} kmod) is running; refusing to probe {}",
            profile.native_service,
            profile.native_kmod,
            device.display()
        ))));
    }
    let reader = fttr_core::zwrt::PeripheralReader::open(device)?;
    let evidence = reader.probe_read_only()?;
    Ok(ZwrtProbeReport {
        board,
        profile,
        evidence,
    })
}

pub(super) fn open() -> io::Result<OpenedDriver> {
    if cfg!(feature = "platform-zte-zx279201") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "both ZX279201 user-space drivers are compiled; refusing ambiguous driver selection",
        ));
    }
    let (hardware, profile) = hardware::ZwrtHardware::open()?;
    Ok(OpenedDriver { profile, hardware })
}

pub(super) fn downstream() -> &'static dyn Downstream {
    vport::downstream()
}

pub(super) fn verify_downstream_port(iface: &str, port_number: u8) -> bool {
    vport::verify_downstream_port(iface, port_number)
}
