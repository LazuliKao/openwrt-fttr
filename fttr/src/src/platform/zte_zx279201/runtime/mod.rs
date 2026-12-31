// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Single-owner hardware runtime for the ZTE ZX279201 GPON mini-OLT backend.
//!
//! Coordinates one driver claim, one RX dispatcher, one `OnuRegistry`,
//! transport and idle-state validation, epoch-checked PLOAM/OMCI/lease/BWmap
//! commits, `Dying_Gasp` retirement, stuck-O4 timeout cleanup, and fail-closed
//! shutdown.

mod alarms;
mod discovery;
mod ipc;
mod lease;
mod retirement;
#[cfg(test)]
mod tests;

pub(crate) use lease::{
    open_epoch, open_transport, revoke_business_for_epoch, send_ploam, Zx201BusinessTransaction,
    Zx201ChannelGuard,
};

use super::driver::{self, PonHardware};
use super::profile::{LinkProfile, PonMode};
use super::{fpp, optical, state::OnuRegistry, status, ONU_COUNT};
use crate::{
    controller::{
        ipc_server, lifetime,
        optical_owner::{OpticalActor, OpticalBackend, OpticalClient},
        service,
    },
    ipc::{self as host_ipc, SubDevice},
    platform::{context::PlatformContext, openwrt::network},
    pon_engine::{
        ploam::{OnuState, PloamFrame},
        PonEngine,
    },
};
use fttr_api::OpticalState;
use lease::check_epoch;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) const DISCOVERY_INTERVAL: Duration = Duration::from_millis(500);
pub(crate) const DISCOVERY_INTERVAL_STEADY: Duration = Duration::from_secs(15);
const EVENT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const PRIVATE_EVENT_POLL_INTERVAL: Duration = Duration::from_millis(60);
const PRIVATE_FAST_POLL_WINDOW: Duration = Duration::from_secs(5);
const COUNTER_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const DOWNSTREAM_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const OPTICAL_RECOVERY_BACKOFF: Duration = Duration::from_secs(5);
const FAST_DISCOVERY_CYCLES: u64 = 40;
const FAST_DISCOVERY_EXTEND_CYCLES: u64 = 16;
pub(crate) const QWIN_CYCLES: u16 = 4;
const MAX_CONSECUTIVE_POLL_ERRORS: u32 = 5;

fn combine_cleanup_error(primary: io::Error, cleanup: Option<io::Error>) -> io::Error {
    match cleanup {
        None => primary,
        Some(err) => io::Error::new(primary.kind(), format!("{primary}; cleanup: {err}")),
    }
}

/// Runtime snapshot reported for IPC/ubus diagnostics.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RuntimeDiagnostics {
    pub initialized: bool,
    pub laser_on: bool,
    pub active_onus: usize,
    pub pending_ranging: usize,
    pub fast_discovery_active: bool,
    pub discovery_cycles: u64,
    pub poll_errors: u32,
    pub bwmap_commits: u64,
    pub last_error: Option<String>,
    pub cleanup_ok: Option<bool>,
}

struct RuntimeState {
    registry: OnuRegistry,
    business_enabled: BTreeSet<u8>,
    allow_business: bool,
    downstream_dirty: bool,
    pending_ploamu: Vec<PloamFrame>,
    saved: bool,
    initialized: bool,
    laser_on: bool,
    discovery_cycles: u64,
    fast_discovery_until_cycle: u64,
    next_retirement_retry: Option<Instant>,
    reboot_rediscovery_after: BTreeMap<([u8; 4], [u8; 4]), Instant>,
    poll_errors: u32,
    bwmap_commits: u64,
    last_error: Option<String>,
    cleanup_ok: Option<bool>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            registry: OnuRegistry::new(),
            business_enabled: BTreeSet::new(),
            allow_business: false,
            downstream_dirty: false,
            pending_ploamu: Vec::new(),
            saved: false,
            initialized: false,
            laser_on: false,
            discovery_cycles: 0,
            fast_discovery_until_cycle: FAST_DISCOVERY_CYCLES,
            next_retirement_retry: None,
            reboot_rediscovery_after: BTreeMap::new(),
            poll_errors: 0,
            bwmap_commits: 0,
            last_error: None,
            cleanup_ok: None,
        }
    }
}

pub(crate) struct Zx201Runtime {
    profile: &'static LinkProfile,
    hw: Arc<dyn PonHardware>,
    downstream: Option<&'static dyn driver::Downstream>,
    /// Serializes all hardware writes (discovery, ranging, BWmap, leases, shutdown).
    hw_lock: Mutex<()>,
    state: Mutex<RuntimeState>,
}

impl Zx201Runtime {
    #[cfg(test)]
    fn with_hardware(hw: Arc<dyn PonHardware>) -> Self {
        Self {
            profile: super::profile::resolve(
                fttr_core::platform::zx279201::Board::G7615Av5,
                u32::MAX,
                PonMode::Gpon,
            )
            .unwrap(),
            hw,
            downstream: None,
            hw_lock: Mutex::new(()),
            state: Mutex::new(RuntimeState::default()),
        }
    }

    pub(crate) fn diagnostics(&self) -> RuntimeDiagnostics {
        let Ok(guard) = self.state.lock() else {
            return RuntimeDiagnostics {
                last_error: Some("zte-zx279201 state lock poisoned".into()),
                ..Default::default()
            };
        };
        let mut active_onus = 0usize;
        let mut pending_ranging = 0usize;
        for id in 0..ONU_COUNT as u8 {
            if let Some(slot) = guard.registry.get(id) {
                match slot.state {
                    OnuState::O5Operation => active_onus += 1,
                    OnuState::O3SerialNumber | OnuState::O4Ranging => pending_ranging += 1,
                    _ => {}
                }
            }
        }
        let fast_discovery_active = active_onus == 0
            || pending_ranging > 0
            || guard.registry.cooldown_count(Instant::now()) > 0
            || !guard.reboot_rediscovery_after.is_empty()
            || guard.discovery_cycles < guard.fast_discovery_until_cycle;
        RuntimeDiagnostics {
            initialized: guard.initialized,
            laser_on: guard.laser_on,
            active_onus,
            pending_ranging,
            fast_discovery_active,
            discovery_cycles: guard.discovery_cycles,
            poll_errors: guard.poll_errors,
            bwmap_commits: guard.bwmap_commits,
            last_error: guard.last_error.clone(),
            cleanup_ok: guard.cleanup_ok,
        }
    }

    pub(crate) fn set_onu_pins(&self, pins: BTreeMap<String, u8>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.registry.set_onu_pins(pins);
        }
    }

    pub(crate) fn set_allocation_blocked(&self, reason: Option<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.registry.set_allocation_blocked(reason);
        }
    }

    fn validate_hardware(&self) -> io::Result<()> {
        self.hw.validate_hardware()
    }

    fn prepare_optics(&self) -> io::Result<()> {
        self.hw.prepare_optics()
    }

    fn acquire_hardware(&self) -> io::Result<()> {
        self.hw.claim_exclusive_rx()?;
        self.validate_hardware()
    }

    fn fence_downstream_locked(&self) -> io::Result<Option<&'static dyn driver::Downstream>> {
        let Some(port) = self.downstream.filter(|port| port.nni_present()) else {
            return Ok(None);
        };
        self.hw.require_ownership()?;
        self.state
            .lock()
            .map_err(|_| io::Error::other("ZX279201 state lock poisoned"))?
            .downstream_dirty = true;
        port.bring_all_ports_down()?;
        Ok(Some(port))
    }

    fn prepare_downstream(&self, stopping: &AtomicBool) -> io::Result<bool> {
        let _guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("ZX279201 hardware lock poisoned"))?;
        let Some(port) = self.fence_downstream_locked()? else {
            return Ok(false);
        };
        port.bring_nni_up(stopping)?;
        let retiring = {
            // Re-run normal ranging/admission for any OMCI-only ONUs. In
            // particular, no previous health decision may open the recovered NNI.
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("ZX279201 state lock poisoned"))?;
            for id in 0..ONU_COUNT as u8 {
                if let Some(epoch) = state.registry.epoch_of(id) {
                    let slot = state.registry.begin_retirement(id, epoch)?;
                    self.hw.retire_omci_route(slot.omcc_gem, epoch);
                    state.note_retirement(&slot, "NNI recovered");
                }
            }
            let pending = state.registry.retiring_slots().next().is_some();
            pending
        };
        if retiring {
            self.reconcile_retirements_locked(true, true)?;
        }
        Ok(true)
    }

    fn quiesce_downstream_locked(&self, remove: bool) -> io::Result<()> {
        let Some(port) = self.downstream else {
            return Ok(());
        };
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("ZX279201 state lock poisoned"))?;
        if !state.downstream_dirty {
            return Ok(());
        }
        if !port.nni_present() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "ZX279201 NNI disappeared before cleanup",
            ));
        }
        self.hw.require_ownership()?;
        port.bring_all_ports_down()?;
        if remove {
            port.remove_ports()?;
        }
        state.downstream_dirty = false;
        Ok(())
    }

    fn invalidate_registrations(&self) {
        let Ok(_hw) = self.hw_lock.lock() else { return };
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.allow_business = false;
        state.business_enabled.clear();
        for id in 0..ONU_COUNT as u8 {
            if let Some(epoch) = state.registry.epoch_of(id) {
                if let Ok(slot) = state.registry.begin_retirement(id, epoch) {
                    self.hw.retire_omci_route(slot.omcc_gem, epoch);
                }
            }
        }
    }

    pub(crate) fn initialize(&self, enable_tx: bool) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        {
            let guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            if guard.initialized {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "zte-zx279201 runtime already initialized",
                ));
            }
            if guard.saved
                || guard.laser_on
                || guard.downstream_dirty
                || guard.registry.retiring_slots().next().is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "ZX279201 cleanup is pending",
                ));
            }
        }

        self.acquire_hardware()?;

        let optics_error = if enable_tx {
            match self.prepare_optics() {
                Ok(()) => None,
                Err(err) if self.hw.optics_cleanup_pending() => {
                    return Err(self.unwind_init_locked(err))
                }
                Err(err) => Some(err),
            }
        } else {
            None
        };
        if !enable_tx || optics_error.is_some() {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            guard.initialized = true;
            guard.laser_on = false;
            guard.last_error = optics_error.map(|err| {
                eprintln!("[-] zte-zx279201: optics preparation failed: {err}; keeping laser OFF");
                err.to_string()
            });
            guard.cleanup_ok = None;
            return Ok(());
        }

        self.program_mac_locked()?;
        if let Err(err) = self.fence_downstream_locked() {
            return Err(self.unwind_init_locked(err));
        }
        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            guard.initialized = true;
            guard.laser_on = false;
            guard.last_error = None;
            guard.cleanup_ok = None;
        }
        if let Err(err) = self.hw.set_laser_enabled(true) {
            return Err(self.unwind_init_locked(err));
        }
        if let Ok(mut guard) = self.state.lock() {
            guard.laser_on = true;
        }
        eprintln!("zte-zx279201: applied profile={}", self.profile.name);
        Ok(())
    }

    fn program_mac_locked(&self) -> io::Result<()> {
        self.state
            .lock()
            .map_err(|_| io::Error::other("ZX279201 state lock poisoned"))?
            .saved = true;
        self.hw
            .init_mac_native(self.profile)
            .map_err(|err| self.unwind_init_locked(err))
    }

    fn unwind_init_locked(&self, err: io::Error) -> io::Error {
        let err = combine_cleanup_error(err, self.shutdown_locked(false).err());
        if let Ok(mut state) = self.state.lock() {
            state.last_error = Some(err.to_string());
        }
        err
    }

    pub(crate) fn set_laser(&self, enabled: bool) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        if enabled {
            let (needs_init, was_enabled) = {
                let state = self
                    .state
                    .lock()
                    .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
                if !state.initialized {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ZX279201 runtime does not own RX",
                    ));
                }
                if state.registry.retiring_slots().next().is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "ZX279201 ONU retirement is pending",
                    ));
                }
                (!state.saved, state.laser_on)
            };
            if was_enabled && !needs_init {
                self.hw.renew_ownership()?;
                if self.hw.read_laser_enabled()? {
                    return Ok(());
                }
                self.state
                    .lock()
                    .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?
                    .laser_on = false;
            }
            if let Err(err) = self.prepare_optics() {
                return Err(self.unwind_init_locked(err));
            }
            if needs_init {
                self.program_mac_locked()?;
                eprintln!("zte-zx279201: applied profile={}", self.profile.name);
            }
            if let Err(err) = self.fence_downstream_locked() {
                return Err(self.unwind_init_locked(err));
            }
        }
        if let Err(err) = self.hw.set_laser_enabled(enabled) {
            return Err(if enabled {
                self.unwind_init_locked(err)
            } else {
                err
            });
        }
        if let Ok(mut guard) = self.state.lock() {
            guard.laser_on = enabled;
            if enabled {
                guard.last_error = None;
            }
        }
        Ok(())
    }

    pub(crate) fn read_pon_mac(&self) -> io::Result<crate::platform::resources::PonMacReadback> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        let actual = self.hw.read_laser_enabled()?;
        let raw = self.hw.read_dtx_tx_cfg().ok();
        if let Ok(mut guard) = self.state.lock() {
            guard.laser_on = actual;
        }
        Ok(crate::platform::resources::PonMacReadback {
            raw,
            tx_enabled: Some(actual),
            fec_enabled: Some(false),
        })
    }

    /// Disarm all active ONUs and turn the laser off while keeping the
    /// controller initialized for master-only standby.
    pub(crate) fn disarm_onus_and_laser_off(&self) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        let had_active_slots = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            let mut had_active_slots = false;
            for id in 0..ONU_COUNT as u8 {
                if let Some(epoch) = guard.registry.epoch_of(id) {
                    let slot = guard.registry.begin_retirement(id, epoch)?;
                    self.hw.retire_omci_route(slot.omcc_gem, epoch);
                    had_active_slots = true;
                }
            }
            guard.business_enabled.clear();
            guard.allow_business = false;
            guard.pending_ploamu.clear();
            guard.fast_discovery_until_cycle =
                guard.discovery_cycles.saturating_add(FAST_DISCOVERY_CYCLES);
            had_active_slots
        };
        if had_active_slots && self.hw.require_ownership().is_ok() {
            let _ = self
                .hw
                .send_ploamd(0xff, fpp::PLOAM_MSG_DEACTIVATE_ONU_ID, &[0; 10], 3);
        }
        let off = self.hw.set_laser_enabled(false);
        if let Ok(mut state) = self.state.lock() {
            if off.is_ok() {
                state.laser_on = false;
            }
        }
        off?;
        let cleanup = self.reconcile_retirements_locked(true, false);
        let ports = self.quiesce_downstream_locked(false);
        cleanup.and(ports)
    }

    fn retry_parked_retirements(&self) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("ZX279201 hardware lock poisoned"))?;
        self.reconcile_retirements_locked(false, false)?;
        self.quiesce_downstream_locked(false)
    }

    pub(crate) fn shutdown(&self) -> io::Result<()> {
        self.shutdown_with_ports(false)
    }

    fn shutdown_with_ports(&self, remove: bool) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        self.shutdown_locked(remove)
    }

    fn shutdown_locked(&self, remove_ports: bool) -> io::Result<()> {
        let (retiring, saved, was_initialized, was_laser_on, downstream_dirty) = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            for id in 0..ONU_COUNT as u8 {
                if let Some(epoch) = guard.registry.epoch_of(id) {
                    let slot = guard.registry.begin_retirement(id, epoch)?;
                    self.hw.retire_omci_route(slot.omcc_gem, epoch);
                }
            }
            let retiring = guard.registry.retiring_slots().next().is_some();
            guard.business_enabled.clear();
            guard.allow_business = false;
            guard.pending_ploamu.clear();
            let was_init = guard.initialized;
            let was_laser = guard.laser_on;
            guard.initialized = false;
            (
                retiring,
                guard.saved,
                was_init,
                was_laser,
                guard.downstream_dirty,
            )
        };

        let restore_needed = saved || self.hw.optics_cleanup_pending();
        if !was_initialized && !was_laser_on && !restore_needed && !retiring && !downstream_dirty {
            return Ok(());
        }

        let mut errors = Vec::new();
        if was_laser_on && self.hw.require_ownership().is_ok() {
            let _ = self
                .hw
                .send_ploamd(0xff, fpp::PLOAM_MSG_DEACTIVATE_ONU_ID, &[0; 10], 3);
        }
        let mut parked = true;
        if restore_needed || was_laser_on || retiring {
            match self.hw.set_laser_enabled(false) {
                Ok(()) => {
                    if let Ok(mut state) = self.state.lock() {
                        state.laser_on = false;
                    }
                }
                Err(err) => {
                    parked = false;
                    errors.push(format!("laser_off: {err}"));
                }
            }
        }
        let retired = if retiring && parked {
            self.reconcile_retirements_locked(true, false)
                .map_err(|err| {
                    errors.push(format!("ONU retirement: {err}"));
                })
                .is_ok()
        } else {
            !retiring
        };
        let ports_closed = if parked {
            self.quiesce_downstream_locked(remove_ports)
                .map_err(|err| {
                    errors.push(format!("downstream: {err}"));
                })
                .is_ok()
        } else {
            false
        };
        // In particular, do not power off the ZWRT MAC or drop its lease
        // while there are still hardware retirements to retry.
        if restore_needed && parked && retired && ports_closed {
            match self.hw.restore_mac() {
                Ok(()) => {
                    if let Ok(mut state) = self.state.lock() {
                        state.saved = false;
                        state.laser_on = false;
                    }
                }
                Err(err) => errors.push(format!("restore: {err}")),
            }
        }

        let ok = errors.is_empty();
        if let Ok(mut guard) = self.state.lock() {
            guard.cleanup_ok = Some(ok);
            if !ok {
                guard.last_error = Some(errors.join("; "));
            }
        }
        if ok {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "zte-zx279201 cleanup errors: {}",
                errors.join("; ")
            )))
        }
    }

    pub(crate) fn ensure_epoch(&self, onu_id: u8, epoch: Option<u64>) -> io::Result<u64> {
        let guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
        check_epoch(&guard.registry, onu_id, epoch)
    }

    /// Sends G.984.3 §9.2.3.10 `Assign_Alloc-ID` for the slot's business
    /// Alloc-ID without touching local T-CONT/GEM forwarding.
    pub(crate) fn prepare_business_alloc_for_epoch(
        &self,
        onu_id: u8,
        epoch: Option<u64>,
    ) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        self.ensure_epoch(onu_id, epoch)?;
        let alloc_id = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(onu_id);
        self.hw.send_assign_alloc_id(onu_id, alloc_id)?;
        Ok(())
    }

    pub(crate) fn business_enabled_for_epoch(
        &self,
        onu_id: u8,
        epoch: Option<u64>,
    ) -> io::Result<bool> {
        let guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
        let _ = check_epoch(&guard.registry, onu_id, epoch)?;
        Ok(guard.business_enabled.contains(&onu_id))
    }

    fn apply_business_forwarding_locked(&self, onu_id: u8, enabled: bool) -> io::Result<()> {
        let alloc_id = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(onu_id);
        if enabled {
            self.hw.set_urx_tcont_entry(alloc_id, onu_id, true)?;
            self.hw.set_gem_dest(alloc_id, fpp::URSM_DEST_ETH_0702)?;
        } else {
            self.hw.set_gem_dest(alloc_id, fpp::URSM_DEST_DROP)?;
            self.hw.set_urx_tcont_entry(alloc_id, onu_id, false)?;
        }
        Ok(())
    }

    fn set_business_forwarding_locked(
        &self,
        onu_id: u8,
        epoch: Option<u64>,
        enabled: bool,
    ) -> io::Result<()> {
        self.ensure_epoch(onu_id, epoch)?;
        self.apply_business_forwarding_locked(onu_id, enabled)?;
        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            let _ = check_epoch(&guard.registry, onu_id, epoch)?;
            if enabled {
                guard.business_enabled.insert(onu_id);
            } else {
                guard.business_enabled.remove(&onu_id);
            }
        }
        self.commit_steady_bwmap_locked()
    }

    /// Enables local business forwarding for the epoch when the kernel NNI
    /// (`fttr0`) is present; OMCI-only bring-up keeps the data path gated.
    pub(crate) fn commit_business_for_epoch(
        &self,
        onu_id: u8,
        epoch: Option<u64>,
    ) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        if !self.business_allowed() {
            self.ensure_epoch(onu_id, epoch)?;
            return Ok(());
        }
        self.set_business_forwarding_locked(onu_id, epoch, true)
    }

    /// Restores the slot's previous local business forwarding state.
    pub(crate) fn restore_business_for_epoch(
        &self,
        onu_id: u8,
        epoch: Option<u64>,
        enabled: bool,
    ) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        self.set_business_forwarding_locked(onu_id, epoch, enabled)
    }

    pub(crate) fn business_allowed(&self) -> bool {
        self.state.lock().is_ok_and(|guard| guard.allow_business)
    }

    pub(crate) fn send_ploam(&self, frame: &PloamFrame, epoch: Option<u64>) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        if frame.onu_id != 0xff {
            let guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            let _ = check_epoch(&guard.registry, frame.onu_id, epoch)?;
        }
        let payload = frame.payload;
        let _ = self
            .hw
            .send_ploamd(frame.onu_id, frame.message_id, &payload, 3)?;
        Ok(())
    }

    pub(crate) fn active_slots(&self) -> io::Result<Vec<super::state::OnuSlot>> {
        let guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
        let mut out = Vec::new();
        for id in 0..ONU_COUNT as u8 {
            if let Some(slot) = guard.registry.get(id) {
                out.push(slot.clone());
            }
        }
        Ok(out)
    }
}

static RUNTIME: OnceLock<Mutex<Option<Arc<Zx201Runtime>>>> = OnceLock::new();

fn runtime_slot() -> &'static Mutex<Option<Arc<Zx201Runtime>>> {
    RUNTIME.get_or_init(|| Mutex::new(None))
}

/// A cancelled health worker must not change a replacement ONU's native mask bit.
pub(super) fn set_health_gate(id: u8, epoch: u64, up: bool) -> io::Result<()> {
    let rt = runtime_slot()
        .lock()
        .map_err(|_| io::Error::other("ZX279201 runtime slot lock poisoned"))?
        .clone();
    let Some(rt) = rt else {
        return Ok(());
    };
    let _hw = rt
        .hw_lock
        .lock()
        .map_err(|_| io::Error::other("ZX279201 hardware lock poisoned"))?;
    let state = rt
        .state
        .lock()
        .map_err(|_| io::Error::other("ZX279201 state lock poisoned"))?;
    if !state.initialized
        || !state.allow_business
        || (up && !state.business_enabled.contains(&id))
        || check_epoch(&state.registry, id, Some(epoch)).is_err()
    {
        return Ok(());
    }
    rt.hw.require_ownership()?;
    match rt.downstream {
        Some(downstream) => downstream.set_port_up(id, up),
        None => Ok(()),
    }
}

fn ensure_runtime() -> io::Result<Arc<Zx201Runtime>> {
    runtime_slot()
        .lock()
        .map_err(|_| io::Error::other("ZX279201 runtime slot lock poisoned"))?
        .clone()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "ZX279201 hardware owner is not running",
            )
        })
}

fn open_runtime(driver: &'static driver::Driver) -> io::Result<Arc<Zx201Runtime>> {
    let opened = (driver.open)()?;
    let downstream = (driver.downstream)();
    Ok(Arc::new(Zx201Runtime {
        profile: opened.profile,
        hw: opened.hardware,
        downstream: Some(downstream),
        hw_lock: Mutex::new(()),
        state: Mutex::new(RuntimeState::default()),
    }))
}

fn publish_runtime(rt: &Arc<Zx201Runtime>) -> io::Result<()> {
    *runtime_slot()
        .lock()
        .map_err(|_| io::Error::other("ZX279201 runtime slot lock poisoned"))? =
        Some(Arc::clone(rt));
    Ok(())
}

fn clear_runtime_slot() {
    if let Ok(mut guard) = runtime_slot().lock() {
        *guard = None;
    }
}

pub(super) fn selected_mode() -> Option<PonMode> {
    Some(runtime_slot().lock().ok()?.as_ref()?.profile.mode)
}

pub(crate) fn runtime_diagnostics() -> Option<RuntimeDiagnostics> {
    runtime_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|rt| rt.diagnostics()))
}

fn collect_online(registry: &OnuRegistry, business_enabled: &BTreeSet<u8>) -> Vec<(u8, bool)> {
    let mut out = Vec::new();
    for id in 0..ONU_COUNT as u8 {
        if let Some(slot) = registry.get(id) {
            if slot.state == OnuState::O5Operation {
                out.push((id, business_enabled.contains(&id)));
            }
        }
    }
    out
}

/// Main ZX279201 resident FTTR controller daemon entrypoint.
pub(super) fn run(platform: PlatformContext, driver: &'static driver::Driver) -> io::Result<()> {
    let _owner = crate::optical::claim_owner()?;
    crate::runtime::block_on(run_async(platform, driver))
}

struct Zx201OpticsBackend<'a> {
    rt: &'a Zx201Runtime,
    ready: bool,
    services: &'a mut service::Services,
    engine: &'a Arc<Mutex<PonEngine>>,
}

impl Zx201OpticsBackend<'_> {
    fn quiesce_onus(&mut self) {
        self.services.stop_all();
        if let Ok(mut engine) = self.engine.lock() {
            let ids: Vec<u8> = engine.active_onus.iter().map(|o| o.onu_id).collect();
            for id in ids {
                status::mark_offline(&mut engine, id, &self.services.states);
            }
        }
        status::clear_all();
    }
}

impl OpticalBackend for Zx201OpticsBackend<'_> {
    fn save_settings(&mut self, settings: fttr_api::OpticalSettings) -> io::Result<()> {
        crate::optical::save(settings)
    }

    fn ready(&self) -> bool {
        self.ready
    }

    fn cleanup_pending(&self) -> bool {
        self.rt.diagnostics().cleanup_ok == Some(false)
    }

    fn mac_tx_allowed(&self) -> bool {
        crate::controller::pon_mac::snapshot().tx_enabled == Some(true)
    }

    fn quiesce(&mut self) -> io::Result<()> {
        self.quiesce_onus();
        let res = self.rt.shutdown();
        optical::invalidate_ddm_cache();
        let readback = self.rt.read_pon_mac();
        let parked = readback.as_ref().is_ok_and(|r| r.tx_enabled == Some(false));
        crate::controller::pon_mac::record(readback);
        res.and_then(|()| {
            if parked {
                Ok(())
            } else {
                Err(io::Error::other("ZX279201 TX OFF readback unconfirmed"))
            }
        })
    }

    fn set_tx(&mut self, enabled: bool) -> io::Result<()> {
        let res = if enabled {
            let enable_laser = crate::optical::settings().downstream_tx_enabled;
            if !self.rt.diagnostics().initialized {
                self.rt.initialize(enable_laser)
            } else {
                Ok(())
            }
        } else {
            self.quiesce()
        };
        optical::invalidate_ddm_cache();
        if !enabled {
            status::clear_all();
        }
        res
    }

    fn reconcile_controls(&mut self, master_enabled: bool) -> io::Result<()> {
        let settings = crate::optical::settings();
        let target_laser = master_enabled && settings.enabled && settings.downstream_tx_enabled;
        let diag = self.rt.diagnostics();
        let transition = if target_laser {
            if diag.initialized && !diag.laser_on {
                let res = self
                    .rt
                    .retry_parked_retirements()
                    .and_then(|()| self.rt.set_laser(true));
                optical::invalidate_ddm_cache();
                res
            } else {
                Ok(())
            }
        } else if diag.laser_on {
            self.quiesce_onus();
            let res = self.rt.disarm_onus_and_laser_off();
            optical::invalidate_ddm_cache();
            res
        } else if diag.initialized {
            self.rt.retry_parked_retirements()
        } else {
            Ok(())
        };
        let result = self.rt.read_pon_mac();
        let err = result.as_ref().err().map(ToString::to_string);
        crate::controller::pon_mac::record(result);
        transition.and_then(|()| err.map_or(Ok(()), |msg| Err(io::Error::other(msg))))
    }

    fn read_tx(&mut self) -> io::Result<bool> {
        Ok(self.rt.diagnostics().initialized)
    }

    fn desired(&self) -> io::Result<bool> {
        crate::optical::load_enabled()
    }

    fn save(&mut self, enabled: bool) -> io::Result<()> {
        crate::optical::save_enabled(enabled)
    }
}

/// Periodic optical state reconciliation with bounded automatic recovery after
/// a transient cleanup failure. Never enables TX while cleanup is still pending.
pub(super) fn reconcile_optical_state(
    optics: &mut OpticalActor,
    backend: &mut impl OpticalBackend,
    next_recovery: &mut Option<Instant>,
    now: Instant,
) -> io::Result<()> {
    if backend.cleanup_pending() {
        optics.state = OpticalState::Unknown;
        backend.quiesce()?;
        if backend.cleanup_pending() {
            return Err(io::Error::other("ZX279201 cleanup remains pending"));
        }
        optics.state = OpticalState::Disabled;
        *next_recovery = Some(now + OPTICAL_RECOVERY_BACKOFF);
        return Ok(());
    }
    match optics.state {
        OpticalState::Enabled => {
            *next_recovery = None;
            let result = optics.reconcile(backend);
            if backend.cleanup_pending() || !backend.read_tx().unwrap_or(false) {
                optics.state = OpticalState::Unknown;
                *next_recovery = Some(now + OPTICAL_RECOVERY_BACKOFF);
            }
            result
        }
        OpticalState::Unknown => {
            optics.state = OpticalState::Disabled;
            if next_recovery.is_none() {
                *next_recovery = Some(now + OPTICAL_RECOVERY_BACKOFF);
            }
            Ok(())
        }
        OpticalState::Disabled => {
            if !next_recovery.is_some_and(|at| now >= at) {
                return Ok(());
            }
            if !matches!(backend.desired(), Ok(true)) {
                *next_recovery = None;
                return Ok(());
            }
            let result = backend
                .set_tx(true)
                .and_then(|()| backend.reconcile_controls(true));
            match result {
                Ok(()) => {
                    optics.state = OpticalState::Enabled;
                    *next_recovery = None;
                    Ok(())
                }
                Err(err) => {
                    optics.state = if backend.cleanup_pending() {
                        OpticalState::Unknown
                    } else {
                        OpticalState::Disabled
                    };
                    *next_recovery = Some(now + OPTICAL_RECOVERY_BACKOFF);
                    Err(err)
                }
            }
        }
    }
}

fn unpublish_slot(
    id: u8,
    engine: &Mutex<PonEngine>,
    services: &mut service::Services,
    published: &mut BTreeMap<u8, u64>,
) {
    published.remove(&id);
    status::clear_port(id);
    services.stop(id);
    if let Ok(mut eng) = engine.lock() {
        status::mark_offline(&mut eng, id, &services.states);
    }
}

fn sync_engine_slots(
    rt: &Zx201Runtime,
    engine: &Mutex<PonEngine>,
    services: &mut service::Services,
    published: &mut BTreeMap<u8, u64>,
    publish_new: bool,
) -> io::Result<()> {
    let slots = rt.active_slots()?;
    let mut active_now = BTreeMap::new();
    for slot in slots {
        if slot.state == OnuState::O5Operation {
            active_now.insert(slot.onu_id, slot);
        }
    }
    let retired: Vec<u8> = published
        .iter()
        .filter(|&(id, epoch)| active_now.get(id).is_none_or(|s| s.epoch != *epoch))
        .map(|(&id, _)| id)
        .collect();
    for id in retired {
        unpublish_slot(id, engine, services, published);
    }
    if !publish_new {
        return Ok(());
    }
    for (id, slot) in active_now {
        if published.get(&id) == Some(&slot.epoch) {
            continue;
        }
        let displaced = engine
            .lock()
            .map_err(|_| io::Error::other("PonEngine lock poisoned"))?
            .confirm_platform_onu_with_rate(
                id,
                slot.vendor,
                slot.serial,
                slot.eq_delay.unwrap_or(0),
                Some("GPON"),
                Some(1.244),
            )
            .map_err(io::Error::other)?;
        for old in displaced {
            published.remove(&old);
            status::clear_port(old);
            services.stop(old);
        }
        published.insert(id, slot.epoch);
        let vendor = String::from_utf8_lossy(&slot.vendor).into_owned();
        services.start(id, vendor);
    }
    Ok(())
}

async fn run_async(platform: PlatformContext, driver: &'static driver::Driver) -> io::Result<()> {
    println!("[*] Starting ZTE ZX279201 FTTR Controller Daemon (Rust fttrd)...");
    let lifetime = tokio::select! {
        result = lifetime::Lifetime::start() => result.map_err(io::Error::other)?,
        _ = crate::runtime::termination() => return Ok(()),
    };
    #[cfg(feature = "acs")]
    crate::acs::start_from_env();

    let _ = host_ipc::ensure_private_dir(Path::new(host_ipc::SUBDEV_DIR));
    let devices: Arc<Mutex<Vec<SubDevice>>> = Arc::new(Mutex::new(Vec::new()));
    let pon_engine = Arc::new(Mutex::new(PonEngine::new(platform.resources())));
    service::init_pon_engine(pon_engine.clone());
    crate::provisioning::start(pon_engine.clone());

    let hardware_ready = Arc::new(AtomicBool::new(false));
    let stopping = Arc::new(AtomicBool::new(false));
    let downstream = (driver.downstream)();
    let downstream_ready = Arc::new(AtomicBool::new(false));
    network::start(
        driver.resources,
        driver.verify_downstream_port,
        downstream_ready.clone(),
        stopping.clone(),
    );

    let (optical_requests, optical_receiver) = mpsc::sync_channel(2);
    let service_states: service::States = Arc::new(Mutex::new(BTreeMap::new()));

    let listener = host_ipc::create_socket_listener()?;
    ipc_server::start(
        listener,
        ipc::ipc_handler(
            devices.clone(),
            pon_engine.clone(),
            service_states.clone(),
            OpticalClient {
                platform,
                requests: optical_requests.clone(),
                hardware_ready: hardware_ready.clone(),
                stopping: stopping.clone(),
            },
        ),
    );
    println!(
        "[+] IPC socket server listening on {}",
        host_ipc::SOCKET_PATH
    );

    let _ubus_thread = super::ubus::start(
        OpticalClient {
            platform,
            requests: optical_requests.clone(),
            hardware_ready: hardware_ready.clone(),
            stopping: stopping.clone(),
        },
        devices.clone(),
        pon_engine.clone(),
        service_states.clone(),
        stopping.clone(),
    );

    let pon_engine_loop = pon_engine.clone();
    let states_loop = service_states.clone();
    let stopping_loop = stopping.clone();
    let ready_loop = hardware_ready.clone();
    let (fault_sender, fault_receiver) = tokio::sync::oneshot::channel::<String>();
    let mut fault_sender = Some(fault_sender);

    let olt_thread = thread::Builder::new()
        .name("zx279201-olt-loop".into())
        .stack_size(256 * 1024)
        .spawn(move || -> io::Result<()> {
            let rt = match open_runtime(driver).and_then(|rt| {
                rt.acquire_hardware()?;
                Ok(rt)
            }) {
                Ok(rt) => rt,
                Err(err) => {
                    if let Some(sender) = fault_sender.take() {
                        let _ = sender.send(format!("ZX279201 hardware acquisition failed: {err}"));
                    }
                    return Err(err);
                }
            };
            let pin_result = match pon_engine_loop.lock() {
                Ok(mut engine) => engine.sync_startup_pins(driver.resources, None),
                Err(_) => {
                    eprintln!("[-] ZX279201 engine lock poisoned; blocking ONU allocation at startup");
                    Err("ZX279201 engine lock poisoned".to_owned())
                }
            };
            match pin_result {
                Ok(pins) => {
                    rt.set_onu_pins(pins);
                    rt.set_allocation_blocked(None);
                }
                Err(error) => {
                    eprintln!("[-] ONU allocation blocked by invalid startup configuration: {error}");
                    rt.set_onu_pins(BTreeMap::new());
                    rt.set_allocation_blocked(Some(error));
                }
            }
            let settings = crate::optical::refresh().unwrap_or(fttr_api::OpticalSettings {
                enabled: false,
                downstream_tx_enabled: false,
                fec_enabled: false,
            });
            let enable_tx = settings.enabled && settings.downstream_tx_enabled;
            let initial = if settings.enabled { rt.initialize(enable_tx) } else { Ok(()) };
            let (ready, state) = match initial.and_then(|()| publish_runtime(&rt)) {
                Ok(()) => (
                    true,
                    if settings.enabled {
                        OpticalState::Enabled
                    } else {
                        OpticalState::Disabled
                    },
                ),
                Err(err) => {
                    let cleanup = rt.shutdown().err();
                    if !stopping_loop.load(Ordering::Acquire) {
                        if let Some(sender) = fault_sender.take() {
                            let _ = sender.send(format!("ZX279201 initialization failed: {err}"));
                        }
                    }
                    return Err(combine_cleanup_error(err, cleanup));
                }
            };
            ready_loop.store(ready, Ordering::Release);
            if ready {
                crate::controller::pon_mac::record(rt.read_pon_mac());
            }

            let mut services = service::Services::new(platform, states_loop);
            #[cfg(feature = "device-hwtc")]
            let mut private_ploam = crate::devices::hwtc::PrivatePloamManager::<u64>::default();
            #[cfg(feature = "device-hwtc")]
            let mut private_fast_until: Option<Instant> = None;
            let mut optics = OpticalActor { state };
            let mut mac_poll = crate::controller::pon_mac::Poll::default();
            let mut temp_comp = optical::TempComp::default();
            let mut published = BTreeMap::new();
            let mut next_discovery = Instant::now();
            let mut next_events = Instant::now();
            let mut next_counters = Instant::now();
            let mut next_downstream = Instant::now();
            let mut next_optical_recovery: Option<Instant> = None;
            let mut allow_business = false;
            let mut was_tx_active = false;
            let mut onu_alarms = alarms::OnuAlarms::from_env();
            let mut poll_errors = 0u32;
            let mut ownership_lost = false;

            while !stopping_loop.load(Ordering::Acquire) {
                let now = Instant::now();
                if ready {
                    if let Err(err) = rt.hw.renew_ownership() {
                        ownership_lost = true;
                        ready_loop.store(false, Ordering::Release);
                        downstream_ready.store(false, Ordering::Release);
                        rt.invalidate_registrations();
                        if let Some(sender) = fault_sender.take() {
                            let _ = sender.send(format!("ZX279201 lost hardware ownership: {err}"));
                        }
                        break;
                    }
                }
                let mut registrations_changed = false;
                for id in services.reboot_pending(now) {
                    if let Some(epoch) = published.get(&id).copied() {
                        registrations_changed = true;
                        if let Err(err) = rt.retire_onu(id, epoch) {
                            eprintln!(
                                "[-] ZX279201 ONU {id} reboot retirement failed: {err}"
                            );
                        }
                    }
                }
                if ready && mac_poll.due() {
                    let mut backend = Zx201OpticsBackend {
                        rt: &rt,
                        ready: ready_loop.load(Ordering::Acquire),
                        services: &mut services,
                        engine: &pon_engine_loop,
                    };
                    let result = reconcile_optical_state(
                        &mut optics,
                        &mut backend,
                        &mut next_optical_recovery,
                        now,
                    );
                    if let Err(err) = result {
                        eprintln!("[-] ZX279201 optical reconcile error: {err}");
                    }
                }
                if now >= next_counters {
                    status::refresh_counters(&published);
                    next_counters = now + COUNTER_REFRESH_INTERVAL;
                }
                let tx_active = optics.state == OpticalState::Enabled
                    && crate::optical::settings().downstream_tx_enabled
                    && crate::controller::pon_mac::snapshot().tx_enabled == Some(true);
                if tx_active && !was_tx_active {
                    next_discovery = now;
                    next_events = now;
                    next_downstream = now;
                }
                was_tx_active = tx_active;
                if !tx_active {
                    allow_business = false;
                    downstream_ready.store(false, Ordering::Release);
                } else if now >= next_downstream && (!allow_business || !downstream.nni_present()) {
                    allow_business = false;
                    downstream_ready.store(false, Ordering::Release);
                    if rt.business_allowed() {
                        rt.invalidate_registrations();
                        registrations_changed = true;
                    }
                    match rt.prepare_downstream(&stopping_loop) {
                        Ok(true) => {
                            allow_business = true;
                            downstream_ready.store(true, Ordering::Release);
                            network::wake();
                            registrations_changed = true;
                            next_discovery = Instant::now();
                        }
                        Ok(false) => (),
                        Err(err) => {
                            registrations_changed = true;
                            eprintln!("[-] ZX279201 NNI {} bring-up: {err}", downstream.nni_name());
                        }
                    }
                    next_downstream = Instant::now() + DOWNSTREAM_RETRY_INTERVAL;
                }
                if tx_active {
                    services.refresh_auth();
                }
                let temp_comp_allowed = tx_active && optical::is_live_signature_verified();
                if let Err(err) = temp_comp.poll(now, temp_comp_allowed) {
                    eprintln!("[-] zte-zx279201: UX3326 temp comp failed (will retry): {err}");
                }
                #[cfg(feature = "device-hwtc")]
                if !tx_active {
                    if let Ok(mut states) = services.states.lock() {
                        private_ploam.clear(&mut states);
                    }
                    private_fast_until = None;
                }
                if tx_active && now >= next_events {
                    match rt.poll_ploamu_events() {
                        Ok(poll) => {
                            if poll.map_changed || registrations_changed {
                                next_discovery = next_discovery.min(Instant::now() + DISCOVERY_INTERVAL);
                                if let Err(err) = sync_engine_slots(
                                    &rt,
                                    &pon_engine_loop,
                                    &mut services,
                                    &mut published,
                                    false,
                                ) {
                                    eprintln!("[-] ZX279201 engine sync error: {err}");
                                } else {
                                    registrations_changed = false;
                                }
                            }
                            #[cfg(feature = "device-hwtc")]
                            {
                                let slots = rt.active_slots().unwrap_or_default();
                                let outgoing = if let Ok(mut states) = services.states.lock() {
                                    let now_ploam = Instant::now();
                                    private_ploam.sync_online(
                                        &mut states,
                                            slots
                                                .iter()
                                            .filter(|s| published.get(&s.onu_id) == Some(&s.epoch))
                                            .map(|s| {
                                                let mut serial8 = [0u8; 8];
                                                serial8[..4].copy_from_slice(&s.vendor);
                                                serial8[4..].copy_from_slice(&s.serial);
                                                (s.onu_id, serial8, 0, s.epoch)
                                            }),
                                        |a, b| a == b,
                                        now_ploam,
                                    );
                                    for frame in &poll.frames {
                                        if crate::devices::hwtc::is_private_ploam_message(
                                            frame.message_id,
                                        ) {
                                            private_ploam.receive(frame, &mut states, now_ploam);
                                        }
                                    }
                                    private_ploam.drain_outgoing(now_ploam)
                                } else {
                                    Vec::new()
                                };
                                if !outgoing.is_empty() || !poll.frames.is_empty() {
                                    private_fast_until =
                                        Some(Instant::now() + PRIVATE_FAST_POLL_WINDOW);
                                }
                                for (id, epoch, frame) in outgoing {
                                    if let Err(err) = rt.send_ploam(&frame, Some(epoch)) {
                                        private_ploam.mark_send_failed(id);
                                        eprintln!(
                                            "[-] ZX279201 ONU {id} private PLOAM send failed: {err}"
                                        );
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            // A later FIFO read can fail after a prior event retired a slot.
                            registrations_changed = true;
                            poll_errors = poll_errors.saturating_add(1);
                            eprintln!(
                                "[-] ZX279201 event poll error ({poll_errors}/{MAX_CONSECUTIVE_POLL_ERRORS}): {err}"
                            );
                        }
                    }
                    #[cfg(feature = "device-hwtc")]
                    let event_interval =
                        if private_fast_until.is_some_and(|until| Instant::now() < until) {
                            PRIVATE_EVENT_POLL_INTERVAL
                        } else {
                            EVENT_POLL_INTERVAL
                        };
                    #[cfg(not(feature = "device-hwtc"))]
                    let event_interval = EVENT_POLL_INTERVAL;
                    next_events = Instant::now() + event_interval;
                }
                registrations_changed |= onu_alarms.poll(&rt, Instant::now(), tx_active, &published);
                if registrations_changed {
                    if let Err(err) = sync_engine_slots(&rt, &pon_engine_loop, &mut services, &mut published, false) {
                        eprintln!("[-] ZX279201 engine sync error: {err}");
                    }
                    next_discovery = next_discovery.min(Instant::now() + DISCOVERY_INTERVAL);
                }
                if tx_active && Instant::now() >= next_discovery {
                    let discovery_res = rt.run_discovery_cycle(allow_business);
                    let publish_new = discovery_res.is_ok();
                    match discovery_res {
                        Ok(()) => {
                            poll_errors = 0;
                            #[cfg(feature = "device-hwtc")]
                            {
                                private_fast_until =
                                    Some(Instant::now() + PRIVATE_FAST_POLL_WINDOW);
                                next_events = Instant::now();
                            }
                        }
                        Err(err) => {
                            poll_errors = poll_errors.saturating_add(1);
                            eprintln!(
                                "[-] ZX279201 discovery cycle error ({poll_errors}/{MAX_CONSECUTIVE_POLL_ERRORS}): {err}"
                            );
                        }
                    }
                    if let Err(err) = sync_engine_slots(&rt, &pon_engine_loop, &mut services, &mut published, publish_new) {
                        eprintln!("[-] ZX279201 engine sync error: {err}");
                    }
                    if poll_errors >= MAX_CONSECUTIVE_POLL_ERRORS {
                        ready_loop.store(false, Ordering::Release);
                        if let Some(sender) = fault_sender.take() {
                            let _ = sender.send("ZX279201 polling lost".into());
                        }
                        break;
                    }
                    let diag = rt.diagnostics();
                    next_discovery = Instant::now()
                        + if diag.fast_discovery_active {
                            DISCOVERY_INTERVAL
                        } else {
                            DISCOVERY_INTERVAL_STEADY
                        };
                }
                let wait = if tx_active {
                    next_discovery
                        .min(next_events)
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(100))
                } else {
                    Duration::from_millis(200)
                };
                if let Ok(request) = optical_receiver.recv_timeout(wait) {
                    let mut backend = Zx201OpticsBackend {
                        rt: &rt,
                        ready: ready_loop.load(Ordering::Acquire),
                        services: &mut services,
                        engine: &pon_engine_loop,
                    };
                    let response = optics.dispatch(&request, &mut backend, &stopping_loop);
                    let _ = request.reply.send(response);
                    if optics.state != OpticalState::Unknown {
                        next_optical_recovery = None;
                    }
                    if !rt.business_allowed() {
                        allow_business = false;
                        downstream_ready.store(false, Ordering::Release);
                    }
                }
            }

            let mut backend = Zx201OpticsBackend {
                rt: &rt,
                ready: ready_loop.load(Ordering::Acquire),
                services: &mut services,
                engine: &pon_engine_loop,
            };
            ready_loop.store(false, Ordering::Release);
            downstream_ready.store(false, Ordering::Release);
            backend.quiesce_onus();
            let cleanup = if ownership_lost {
                // Hardware and its ports may now belong to another owner.
                // Dropping the FD lets the kernel park TX if it is still ours.
                #[cfg(feature = "platform-zte-zx279201-zwrt")]
                optical::invalidate_live_calibration();
                Err(io::Error::other("hardware ownership lost before shutdown"))
            } else {
                rt.shutdown_with_ports(!crate::runtime::is_restart_shutdown())
            };
            clear_runtime_slot();
            cleanup
        })?;

    let mut exit_err = None;
    tokio::select! {
        result = lifetime.wait(devices.clone()) => {
            eprintln!("[-] Controller supervision stopped: {result:?}");
            exit_err = Some(io::Error::other("controller supervision stopped"));
        }
        _ = crate::runtime::termination() => {
            println!("[*] Termination signal received; shutting down ZTE ZX279201 FTTR controller...");
        }
        result = fault_receiver => {
            let msg = match result {
                Ok(fault) => fault,
                Err(_) => "ZX279201 OLT runtime thread exited unexpectedly".into(),
            };
            eprintln!("[-] {msg}");
            exit_err = Some(io::Error::other(msg));
        }
    }

    stopping.store(true, Ordering::Release);
    network::wake();
    crate::runtime::request_stop();
    let join_handle = crate::runtime::spawn_blocking(move || olt_thread.join());
    let (joined, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(3), join_handle),
        crate::runtime::shutdown()
    );
    let cleanup = match joined {
        Ok(Ok(Ok(result))) => result,
        result => Err(io::Error::other(format!(
            "ZX279201 shutdown not confirmed: {result:?}"
        ))),
    };
    crate::controller::mqtt_bridge::shutdown();
    crate::controller::acs_bridge::shutdown();
    #[cfg(feature = "smartlink")]
    crate::smartlink::service::stop_runtime();
    #[cfg(feature = "acs")]
    crate::acs::shutdown();
    match exit_err {
        None => cleanup,
        Some(err) => Err(combine_cleanup_error(err, cleanup.err())),
    }
}
