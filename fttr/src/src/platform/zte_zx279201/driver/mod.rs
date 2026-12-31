// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Compile-time driver backend selection and private I/O boundary for ZX279201.
//!
//! Shared runtime code only depends on these traits. The selected backend owns
//! device ABI access, RX FIFO/OMCI transport, optical control, and downstream
//! business ports. Only one backend may be compiled into a release image; an
//! all-platforms build compiles both and fails closed before runtime access.

pub mod optics;
#[cfg(feature = "platform-zte-zx279201-zwrt")]
pub mod zwrt;
#[cfg(feature = "platform-zte-zx279201")]
pub mod zx279201_uapi;

#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
use super::{fpp, profile::LinkProfile};
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
use crate::pon_engine::omci::session::OmciTransport;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
use std::{
    io,
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

/// Hardware handle injected into the shared runtime.
///
/// Lifecycle ownership, snapshot/restore state, and OMCI transport lifetime stay
/// behind the backend. PLOAM/DBA/T-CONT/GEM/alarm operations remain explicit so
/// deterministic fault-injection tests keep their existing seam.
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
#[allow(dead_code)]
pub(super) trait PonHardware: Send + Sync {
    /// Validate transport readiness, idle PON state, private TPIDs, and chip.
    fn validate_hardware(&self) -> io::Result<()>;
    /// Claim exclusive ownership before validating mutable hardware state.
    fn claim_exclusive_rx(&self) -> io::Result<()>;
    fn prepare_optics(&self) -> io::Result<()>;
    fn optics_cleanup_pending(&self) -> bool {
        false
    }
    fn renew_ownership(&self) -> io::Result<()> {
        Ok(())
    }
    /// Unlike periodic renewal, require a live claim for downstream mutations.
    fn require_ownership(&self) -> io::Result<()> {
        self.renew_ownership()
    }
    /// Configure the native MAC and retain the pre-runtime register snapshot
    /// inside the backend for later restore.
    fn init_mac_native(&self, profile: &LinkProfile) -> io::Result<()>;
    fn restore_mac(&self) -> io::Result<()>;
    fn set_laser_enabled(&self, enabled: bool) -> io::Result<()>;
    fn read_laser_enabled(&self) -> io::Result<bool>;
    fn read_dtx_tx_cfg(&self) -> io::Result<u32>;
    fn send_ploamd(
        &self,
        onu_id: u8,
        msg_id: u8,
        payload: &[u8; 10],
        repeats: u8,
    ) -> io::Result<u32>;
    fn send_extended_burst_length(&self, onu_id: u8, pre: u8, ranged: u8) -> io::Result<u32>;
    fn send_configure_port_id(&self, onu_id: u8, gem_port: u16, activate: bool) -> io::Result<u32>;
    fn send_assign_alloc_id(&self, onu_id: u8, alloc_id: u16) -> io::Result<u32>;
    fn set_urx_tcont_entry(&self, alloc_id: u16, onu_id: u8, enable: bool) -> io::Result<()>;
    fn set_gem_dest(&self, gem_id: u16, dest: u8) -> io::Result<()>;
    fn dba_commit_gpon_bwmap(&self, entries: &[(u32, u32)], cycles: u16) -> io::Result<u8>;
    fn wait_bwmap_switch(&self) -> io::Result<()>;
    fn reset_idle_bwmap(&self) -> io::Result<()>;
    fn poll_ploamu(&self) -> io::Result<Option<fpp::PloamuEntry>>;
    fn read_onu_alarm_word(&self, onu_id: u8) -> io::Result<u32>;
    /// Open an epoch-bound OMCI transport owned by this backend.
    fn open_omci_transport(
        &self,
        _omcc_gem: u16,
        _epoch: u64,
    ) -> io::Result<Box<dyn OmciTransport>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "OMCI transport is not provided by this hardware handle",
        ))
    }
    /// Drop any RX route bound to a retired ONU epoch.
    fn retire_omci_route(&self, _omcc_gem: u16, _epoch: u64) {}
    fn flush_business_gem(&self, _gem: u16) -> io::Result<()> {
        Ok(())
    }
}

/// Outcome of retiring a backend's downstream business port for an ONU-ID.
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RetireCompletion {
    /// Forwarding revoked and downstream state cleared synchronously.
    Confirmed,
    /// Forwarding revoked and asynchronous purge submitted; keep the ONU-ID
    /// out of reuse for the given bounded cooldown window.
    Cooldown(Duration),
}

/// Downstream business-port lifecycle injected into shared runtime/health/status.
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
#[allow(dead_code)]
pub(super) trait Downstream: Send + Sync {
    fn nni_present(&self) -> bool;
    fn nni_name(&self) -> &'static str;
    fn bring_nni_up(&self, stopping: &AtomicBool) -> io::Result<()>;
    fn is_owned_port(&self, iface: &str, onu_id: u8) -> bool;
    fn set_port_up(&self, onu_id: u8, up: bool) -> io::Result<()>;
    fn bring_all_ports_down(&self) -> io::Result<()>;
    fn remove_ports(&self) -> io::Result<()>;
    fn gem_vid(&self, onu_id: u8) -> u16;
    /// Shared aggregate NNI used when the backend has no per-ONU interface.
    fn aggregate_interface(&self) -> Option<&'static str> {
        None
    }
    /// Revoke forwarding and clear/submit downstream purge for an ONU-ID.
    fn retire_port(&self, onu_id: u8) -> io::Result<RetireCompletion>;
}

#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
#[allow(dead_code)]
pub(super) struct OpenedDriver {
    pub(super) profile: &'static LinkProfile,
    pub(super) hardware: Arc<dyn PonHardware>,
}

#[cfg(all(
    feature = "platform-zte-zx279201",
    not(feature = "platform-zte-zx279201-zwrt")
))]
static SELECTED: Option<Driver> = Some(Driver {
    resources: &zx279201_uapi::resources::RESOURCES,
    open: zx279201_uapi::open,
    downstream: zx279201_uapi::downstream,
    verify_downstream_port: zx279201_uapi::vport::is_downstream_port,
    diagnostics: Some(&super::diagnostics::Zx279201Diagnostics),
});

#[cfg(all(
    feature = "platform-zte-zx279201-zwrt",
    not(feature = "platform-zte-zx279201")
))]
static SELECTED: Option<Driver> = Some(Driver {
    resources: &zwrt::resources::RESOURCES,
    open: zwrt::open,
    downstream: zwrt::downstream,
    verify_downstream_port: zwrt::verify_downstream_port,
    diagnostics: None,
});

#[cfg(all(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
static SELECTED: Option<Driver> = None;

pub(super) struct Driver {
    pub(super) resources: &'static crate::platform::resources::Resources,
    pub(super) open: fn() -> io::Result<OpenedDriver>,
    pub(super) downstream: fn() -> &'static dyn Downstream,
    pub(super) verify_downstream_port: fn(&str, u8) -> bool,
    pub(super) diagnostics: Option<&'static dyn crate::platform::backend::PlatformDiagnostics>,
}

pub(super) fn selected() -> io::Result<&'static Driver> {
    SELECTED.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "multiple ZX279201 driver backends are compiled; select exactly one",
        )
    })
}
