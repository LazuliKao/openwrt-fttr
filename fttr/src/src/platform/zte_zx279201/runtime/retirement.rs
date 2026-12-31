// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

use super::super::{driver::RetireCompletion, fpp, state::OnuSlot};
use super::{RuntimeState, Zx201Runtime, FAST_DISCOVERY_EXTEND_CYCLES};
use std::{
    io,
    time::{Duration, Instant},
};

const RETRY_INTERVAL: Duration = Duration::from_secs(1);
// An ONU can answer discovery for several seconds after the reboot ACK,
// before it stops transmitting. Do not assign it again during that window.
const REBOOT_DISCOVERY_HOLDOFF: Duration = Duration::from_secs(10);

impl RuntimeState {
    /// Completes the logical retirement immediately, before retryable FPP cleanup.
    pub(super) fn note_retirement(&mut self, slot: &OnuSlot, reason: &str) {
        self.business_enabled.remove(&slot.onu_id);
        self.fast_discovery_until_cycle = self.fast_discovery_until_cycle.max(
            self.discovery_cycles
                .saturating_add(FAST_DISCOVERY_EXTEND_CYCLES),
        );
        eprintln!(
            "zte-zx279201: {reason} onu={} epoch={} -> retired",
            slot.onu_id, slot.epoch
        );
    }
}

impl Zx201Runtime {
    pub(crate) fn retire_onu(&self, onu_id: u8, epoch: u64) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            let slot = guard.registry.begin_retirement(onu_id, epoch)?;
            self.hw.retire_omci_route(slot.omcc_gem, epoch);
            guard.reboot_rediscovery_after.insert(
                (slot.vendor, slot.serial),
                Instant::now() + REBOOT_DISCOVERY_HOLDOFF,
            );
            guard.note_retirement(&slot, "OMCI reboot acknowledged");
        }
        self.reconcile_retirements_locked(true, true)
    }

    pub(super) fn retire_optical_alarm_slots(&self, slots: &[(u8, u64)]) -> io::Result<bool> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        let mut changed = false;
        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            for &(id, epoch) in slots {
                if let Ok(slot) = guard.registry.begin_retirement(id, epoch) {
                    self.hw.retire_omci_route(slot.omcc_gem, epoch);
                    guard.note_retirement(&slot, "persistent URX LOSi/LOFi");
                    changed = true;
                }
            }
        }
        if changed {
            if let Err(err) = self.reconcile_retirements_locked(true, true) {
                eprintln!("zte-zx279201: optical retirement cleanup pending: {err}");
            }
        }
        Ok(changed)
    }

    /// The optical owner calls this under hw_lock, outside any discovery/ranging window.
    /// Do not reuse an ONU-ID until its GEM/TCONT entries and old grants are gone.
    pub(super) fn reconcile_retirements_locked(
        &self,
        force: bool,
        notify_onu: bool,
    ) -> io::Result<()> {
        let (slots, tx_active): (Vec<_>, _) = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            let now = Instant::now();
            if (!force && guard.next_retirement_retry.is_some_and(|at| now < at))
                || (!force && guard.registry.retiring_slots().next().is_none())
            {
                return Ok(());
            }
            guard.next_retirement_retry = Some(now + RETRY_INTERVAL);
            (
                guard.registry.retiring_slots().cloned().collect(),
                guard.laser_on,
            )
        };
        if tx_active || !slots.is_empty() {
            self.hw.require_ownership()?;
        }
        let mut cleaned = Vec::new();
        let mut errors = Vec::new();
        for slot in &slots {
            match self.cleanup_onu_resources_locked(slot, notify_onu) {
                Ok(completion) => cleaned.push((slot, completion)),
                Err(err) => errors.push(format!("ONU {} epoch {}: {err}", slot.onu_id, slot.epoch)),
            }
        }
        let grants = if tx_active {
            self.commit_steady_bwmap_locked().and_then(|()| {
                if slots.is_empty() {
                    Ok(())
                } else {
                    self.hw.wait_bwmap_switch()
                }
            })
        } else if slots.is_empty() {
            Ok(())
        } else {
            // A parked transmitter cannot be relied on to drive a bank
            // switch. Replace both banks with idle entries before reuse.
            self.hw.reset_idle_bwmap()
        };
        if let Err(err) = grants {
            errors.push(format!("steady BWmap: {err}"));
            return Err(io::Error::other(errors.join("; ")));
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
        for (slot, completion) in cleaned {
            if let RetireCompletion::Cooldown(duration) = completion {
                guard.registry.set_cooldown(slot.onu_id, duration);
            }
            guard.registry.finish_retirement(slot.onu_id, slot.epoch);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }

    pub(super) fn cleanup_onu_resources_locked(
        &self,
        slot: &OnuSlot,
        notify_onu: bool,
    ) -> io::Result<RetireCompletion> {
        let OnuSlot {
            onu_id,
            epoch,
            omcc_gem,
            ..
        } = *slot;
        self.hw.retire_omci_route(omcc_gem, epoch);
        self.hw.require_ownership()?;
        let alloc_id = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(onu_id);
        let mut errors = Vec::new();
        let completion = match self
            .downstream
            .map_or(Ok(RetireCompletion::Confirmed), |port| {
                port.retire_port(onu_id)
            }) {
            Ok(completion) => completion,
            Err(error) => {
                errors.push(format!("downstream_port: {error}"));
                RetireCompletion::Confirmed
            }
        };
        if notify_onu {
            if let Err(err) =
                self.hw
                    .send_ploamd(onu_id, fpp::PLOAM_MSG_DEACTIVATE_ONU_ID, &[0; 10], 3)
            {
                eprintln!("ZX279201 ONU {onu_id}: retirement notification failed: {err}");
            }
        }
        for (label, result) in [
            (
                "gem_omcc_drop",
                self.hw.set_gem_dest(omcc_gem, fpp::URSM_DEST_DROP),
            ),
            (
                "gem_data_drop",
                self.hw.set_gem_dest(alloc_id, fpp::URSM_DEST_DROP),
            ),
            (
                "tcont_data_off",
                self.hw.set_urx_tcont_entry(alloc_id, onu_id, false),
            ),
            (
                "tcont_omcc_off",
                self.hw
                    .set_urx_tcont_entry(u16::from(onu_id), onu_id, false),
            ),
        ] {
            if let Err(err) = result {
                errors.push(format!("{label}: {err}"));
            }
        }
        if let Err(err) = self.hw.flush_business_gem(alloc_id) {
            errors.push(format!("business GEM flush: {err}"));
        }
        if errors.is_empty() {
            Ok(completion)
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }
}
