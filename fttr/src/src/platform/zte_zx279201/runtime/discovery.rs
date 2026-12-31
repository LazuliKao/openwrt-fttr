// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! GPON discovery, ranging, `Dying_Gasp` event handling, stuck-O4 retirement,
//! and steady-state BWmap commits for `Zx201Runtime`.

use super::{collect_online, Zx201Runtime, FAST_DISCOVERY_EXTEND_CYCLES, QWIN_CYCLES};
use crate::{
    platform::zte_zx279201::{fpp, ONU_COUNT},
    pon_engine::ploam::{OnuState, PloamFrame, PLOAM_UPSTREAM_DYING_GASP},
};
use std::{
    io, thread,
    time::{Duration, Instant},
};

#[derive(Debug, Default)]
pub(crate) struct PloamuPoll {
    pub(crate) map_changed: bool,
    pub(crate) frames: Vec<PloamFrame>,
}

impl Zx201Runtime {
    fn handle_ploamu_entry_locked(
        &self,
        entry: fpp::PloamuEntry,
        map_changed: &mut bool,
        frames: &mut Vec<PloamFrame>,
    ) -> io::Result<()> {
        if entry.crc_error {
            return Ok(());
        }
        if entry.msg_id == PLOAM_UPSTREAM_DYING_GASP {
            if self.handle_dying_gasp_locked(entry.onu_id)? {
                *map_changed = true;
            }
        } else if entry.msg_id == fpp::PLOAMU_MSG_ACK {
            eprintln!(
                "zte-zx279201: PLOAMu ACK onu={} dm_id=0x{:02x} bytes={:02x?}",
                entry.onu_id,
                entry.payload[0],
                &entry.payload[1..]
            );
        } else if entry.msg_id != fpp::PLOAMU_MSG_SN_ONU {
            frames.push(PloamFrame::new(entry.onu_id, entry.msg_id, entry.payload));
        }
        Ok(())
    }

    /// Drain any pending upstream PLOAMu events (e.g. `Dying_Gasp`, `ACK`, private PLOAM)
    /// without opening a quiet window. Costs a single `upppfdts` read when idle.
    pub(crate) fn poll_ploamu_events(&self) -> io::Result<PloamuPoll> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        let mut frames = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            if !guard.laser_on {
                return Ok(PloamuPoll::default());
            }
            std::mem::take(&mut guard.pending_ploamu)
        };
        let mut map_changed = false;
        let drain_res = (|| -> io::Result<()> {
            while let Some(entry) = self.hw.poll_ploamu()? {
                self.handle_ploamu_entry_locked(entry, &mut map_changed, &mut frames)?;
            }
            Ok(())
        })();
        if let Err(err) = self.reconcile_retirements_locked(map_changed, true) {
            eprintln!("zte-zx279201: retirement BWmap update pending: {err}");
        }
        if let Err(err) = drain_res {
            // A failed read does not undo events handled earlier in this drain.
            if let Ok(mut guard) = self.state.lock() {
                guard.pending_ploamu = frames;
            }
            return Err(err);
        }
        Ok(PloamuPoll {
            map_changed,
            frames,
        })
    }

    pub(super) fn handle_dying_gasp_locked(&self, onu_id: u8) -> io::Result<bool> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
        let Some(slot) = guard.registry.get(onu_id) else {
            return Ok(false);
        };
        if slot.state != OnuState::O5Operation {
            return Ok(false);
        }
        let epoch = slot.epoch;
        let retired = guard.registry.begin_retirement(onu_id, epoch)?;
        self.hw.retire_omci_route(retired.omcc_gem, epoch);
        guard.note_retirement(&retired, "Dying_Gasp");
        Ok(true)
    }

    pub(crate) fn run_discovery_cycle(&self, allow_business: bool) -> io::Result<()> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            guard.allow_business = allow_business;
            if !guard.laser_on {
                return Ok(());
            }
            let now = Instant::now();
            guard
                .reboot_rediscovery_after
                .retain(|_, until| *until > now);
        }

        let mut map_changed = false;
        let mut assigned_any = false;
        let mut sn_collision = false;
        let mut assigned_this_cycle = std::collections::BTreeSet::new();
        let mut pending_frames = Vec::new();
        let profile = self.profile;
        let (t3_pre, t3_ranged) = profile.t3;
        let cycle_res = (|| -> io::Result<()> {
            let sn_map = fpp::build_gpon_discovery_bwmap(fpp::GPON_ALLOC_ID_SN, true);
            self.hw.send_ploamd(
                0xff,
                fpp::PLOAM_MSG_UPSTREAM_OVERHEAD,
                &profile.upstream_overhead,
                3,
            )?;
            self.hw
                .send_extended_burst_length(0xff, t3_pre, t3_ranged)?;

            for attempt in 0..2 {
                self.hw
                    .send_ploamd(0xff, fpp::PLOAM_MSG_SN_MASK, &[0; 10], 3)?;
                self.hw.dba_commit_gpon_bwmap(&sn_map, QWIN_CYCLES)?;
                thread::sleep(Duration::from_millis(5));

                while let Some(entry) = self.hw.poll_ploamu()? {
                    if !entry.is_sn_response {
                        self.handle_ploamu_entry_locked(
                            entry,
                            &mut map_changed,
                            &mut pending_frames,
                        )?;
                        continue;
                    }
                    if !entry.crc_error && entry.msg_id != fpp::PLOAMU_MSG_SN_ONU {
                        self.handle_ploamu_entry_locked(
                            entry,
                            &mut map_changed,
                            &mut pending_frames,
                        )?;
                        continue;
                    }
                    if entry.crc_error {
                        sn_collision = true;
                        continue;
                    }
                    let Some((vendor, serial)) = entry.serial_number() else {
                        continue;
                    };
                    if assigned_this_cycle.contains(&(vendor, serial)) {
                        continue;
                    }
                    let discovered = {
                        let mut guard = self
                            .state
                            .lock()
                            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
                        if guard
                            .reboot_rediscovery_after
                            .contains_key(&(vendor, serial))
                        {
                            continue;
                        }
                        let (slot, retired_o5) = match guard.registry.discover_on_sn(vendor, serial)
                        {
                            Ok(pair) => pair,
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    io::ErrorKind::InvalidInput
                                        | io::ErrorKind::AddrInUse
                                        | io::ErrorKind::OutOfMemory
                                ) =>
                            {
                                eprintln!(
                                    "zte-zx279201: skipping discovery for {}: {err}",
                                    super::super::state::format_masked_sn(vendor, serial)
                                );
                                continue;
                            }
                            Err(err) => return Err(err),
                        };
                        if let Some(old) = retired_o5 {
                            self.hw.retire_omci_route(old.omcc_gem, old.epoch);
                            guard.note_retirement(&old, "serial rediscovery");
                            map_changed = true;
                        }
                        slot
                    };
                    let Some(slot) = discovered else {
                        continue;
                    };
                    if slot.state == OnuState::O3SerialNumber {
                        let assign = slot.assign_onu_id_frame();
                        let assign_pl = assign.payload;
                        self.hw
                            .send_ploamd(assign.onu_id, assign.message_id, &assign_pl, 3)?;
                        self.hw
                            .set_urx_tcont_entry(u16::from(slot.onu_id), slot.onu_id, true)?;
                        let mut guard = self
                            .state
                            .lock()
                            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
                        guard.registry.mark_assigned(slot.onu_id, slot.epoch)?;
                        assigned_any = true;
                        assigned_this_cycle.insert((vendor, serial));
                        eprintln!(
                            "zte-zx279201: O3->O4 onu={} epoch={} sn={}",
                            slot.onu_id,
                            slot.epoch,
                            slot.masked_sn()
                        );
                    }
                }

                if assigned_any || !sn_collision || attempt > 0 {
                    break;
                }
            }

            let to_range = {
                let guard = self
                    .state
                    .lock()
                    .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
                let mut list = Vec::new();
                for id in 0..ONU_COUNT as u8 {
                    if let Some(slot) = guard.registry.get(id) {
                        if slot.state == OnuState::O4Ranging {
                            list.push(slot.clone());
                        }
                    }
                }
                list
            };

            for slot in to_range {
                let rng_map = fpp::build_gpon_discovery_bwmap(u16::from(slot.onu_id), false);
                self.hw.dba_commit_gpon_bwmap(&rng_map, QWIN_CYCLES)?;
                thread::sleep(Duration::from_millis(6));
                let mut ranged_entry = None;
                while let Some(entry) = self.hw.poll_ploamu()? {
                    if !entry.crc_error
                        && entry.is_ranging
                        && entry.msg_id == fpp::PLOAMU_MSG_SN_ONU
                        && entry.onu_id == slot.onu_id
                    {
                        ranged_entry = Some(entry);
                        break;
                    }
                    self.handle_ploamu_entry_locked(entry, &mut map_changed, &mut pending_frames)?;
                }
                if let Some(entry) = ranged_entry {
                    let eqd = fpp::calc_eqd_bits(&entry);
                    self.hw
                        .send_extended_burst_length(slot.onu_id, t3_pre, t3_ranged)?;
                    let delay = slot.assign_delay_frame(eqd);
                    let delay_pl = delay.payload;
                    self.hw
                        .send_ploamd(delay.onu_id, delay.message_id, &delay_pl, 3)?;
                    self.hw
                        .send_configure_port_id(slot.onu_id, slot.omcc_gem, true)?;
                    self.hw
                        .set_urx_tcont_entry(u16::from(slot.onu_id), slot.onu_id, true)?;
                    self.hw
                        .set_gem_dest(slot.omcc_gem, fpp::URSM_DEST_OMCI_0701)?;
                    if allow_business {
                        let alloc_id = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(slot.onu_id);
                        self.hw.send_assign_alloc_id(slot.onu_id, alloc_id)?;
                        self.apply_business_forwarding_locked(slot.onu_id, true)?;
                    }
                    {
                        let mut guard = self
                            .state
                            .lock()
                            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
                        guard.registry.mark_ranged(slot.onu_id, slot.epoch, eqd)?;
                        if allow_business {
                            guard.business_enabled.insert(slot.onu_id);
                        } else {
                            guard.business_enabled.remove(&slot.onu_id);
                        }
                    }
                    map_changed = true;
                    eprintln!(
                        "zte-zx279201: O4->O5 onu={} epoch={} sn={} eqd_bits={eqd} svc={allow_business}",
                        slot.onu_id,
                        slot.epoch,
                        slot.masked_sn()
                    );
                } else {
                    let mut guard = self
                        .state
                        .lock()
                        .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
                    let expired = guard.registry.note_ranging_miss(slot.onu_id, slot.epoch)?;
                    if let Some(dead) = expired {
                        self.hw.retire_omci_route(dead.omcc_gem, dead.epoch);
                        guard.note_retirement(&dead, "O4 ranging timeout");
                        map_changed = true;
                    }
                }
            }
            Ok(())
        })();

        // Always restore the steady BWmap for online ONUs even if the cycle hit an error.
        let has_online = self.state.lock().is_ok_and(|guard| {
            !collect_online(&guard.registry, &guard.business_enabled).is_empty()
        });
        let restore_res = if map_changed || has_online {
            self.reconcile_retirements_locked(true, true)
        } else {
            self.reconcile_retirements_locked(false, true)
        };
        if let Ok(mut guard) = self.state.lock() {
            guard.pending_ploamu.extend(pending_frames);
            guard.discovery_cycles = guard.discovery_cycles.wrapping_add(1);
            if assigned_any || sn_collision || map_changed {
                guard.fast_discovery_until_cycle = guard.fast_discovery_until_cycle.max(
                    guard
                        .discovery_cycles
                        .saturating_add(FAST_DISCOVERY_EXTEND_CYCLES),
                );
            }
            guard.poll_errors = 0;
        }
        cycle_res.and(restore_res)
    }

    pub(super) fn commit_steady_bwmap_locked(&self) -> io::Result<()> {
        let online = {
            let guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
            collect_online(&guard.registry, &guard.business_enabled)
        };
        let steady = fpp::build_gpon_steady_bwmap(&online);
        self.hw.dba_commit_gpon_bwmap(&steady, 0)?;
        if let Ok(mut guard) = self.state.lock() {
            guard.bwmap_commits = guard.bwmap_commits.wrapping_add(1);
        }
        Ok(())
    }
}
