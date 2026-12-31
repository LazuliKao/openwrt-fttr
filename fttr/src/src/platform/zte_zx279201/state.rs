// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ONU discovery, ONU-ID allocation, and epoch tracking
//! for the ZTE ZX279201 GPON mini-OLT backend.
#![allow(dead_code)]

use crate::pon_engine::ploam::{OnuState, PloamFrame};
use std::{
    collections::BTreeMap,
    io,
    time::{Duration, Instant},
};

/// GPON ONU-ID pool managed by the mini-OLT (`fttr1..fttr16`).
pub const MAX_ONU_ID: u8 = (super::ONU_COUNT as u8) - 1;
/// Consecutive ranging windows without an O4 response before retiring a slot.
pub const MAX_O4_RANGING_ATTEMPTS: u8 = 12;

/// Canonical uppercase 12-char GPON serial number (`VENDOR[4] + 8 hex`).
pub fn format_sn(vendor: [u8; 4], sn: [u8; 4]) -> String {
    crate::pon_engine::ploam::GponOnu::new(0, vendor, sn)
        .full_sn_str()
        .to_ascii_uppercase()
}

/// Redacted representation of an 8-byte GPON serial number (`VENDOR[4] + SN[4]`).
pub fn format_masked_sn(vendor: [u8; 4], sn: [u8; 4]) -> String {
    let vendor_ascii: String = vendor
        .iter()
        .map(|&b| {
            if b.is_ascii_alphanumeric() {
                b as char
            } else {
                '?'
            }
        })
        .collect();
    format!("{vendor_ascii}****{:02X}{:02X}", sn[2], sn[3])
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnuSlot {
    pub onu_id: u8,
    pub epoch: u64,
    pub vendor: [u8; 4],
    pub serial: [u8; 4],
    pub state: OnuState,
    pub eq_delay: Option<u32>,
    pub omcc_gem: u16,
    pub o4_attempts: u8,
}

impl OnuSlot {
    pub fn masked_sn(&self) -> String {
        format_masked_sn(self.vendor, self.serial)
    }

    pub fn assign_onu_id_frame(&self) -> PloamFrame {
        PloamFrame::assign_onu_id(self.onu_id, self.vendor, self.serial)
    }

    pub fn assign_delay_frame(&self, delay_bits: u32) -> PloamFrame {
        PloamFrame::assign_delay(self.onu_id, delay_bits)
    }
}

/// In-memory ONU registration table tracking monotonically increasing epochs
/// and optional per-SN fixed ONU-ID reservations so stale OMCI/GEM consumers
/// cannot reuse a retired registration.
#[derive(Debug, Default)]
pub struct OnuRegistry {
    next_epoch: u64,
    slots: BTreeMap<u8, OnuSlot>,
    retiring: BTreeMap<u8, OnuSlot>,
    cooldown_until: BTreeMap<u8, Instant>,
    onu_pins: BTreeMap<String, u8>,
    allocation_blocked: Option<String>,
}

impl OnuRegistry {
    pub fn new() -> Self {
        Self {
            next_epoch: 1,
            slots: BTreeMap::new(),
            retiring: BTreeMap::new(),
            cooldown_until: BTreeMap::new(),
            onu_pins: BTreeMap::new(),
            allocation_blocked: None,
        }
    }

    pub fn set_onu_pins(&mut self, pins: BTreeMap<String, u8>) {
        self.onu_pins = pins
            .into_iter()
            .map(|(sn, id)| (sn.to_ascii_uppercase(), id))
            .collect();
    }

    pub fn set_allocation_blocked(&mut self, reason: Option<String>) {
        self.allocation_blocked = reason;
    }

    fn require_allocation_allowed(&self) -> io::Result<()> {
        if let Some(reason) = &self.allocation_blocked {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("allocation blocked by startup configuration: {reason}"),
            ));
        }
        Ok(())
    }

    fn allocate_onu_id(&self, vendor: [u8; 4], serial: [u8; 4]) -> io::Result<u8> {
        self.require_allocation_allowed()?;
        let now = Instant::now();
        let identity = format_sn(vendor, serial);
        if let Some(&pinned) = self.onu_pins.get(&identity) {
            if pinned > MAX_ONU_ID {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("pinned ONU-ID {pinned} exceeds hardware range 0..={MAX_ONU_ID}"),
                ));
            }
            if self.slots.contains_key(&pinned)
                || self.retiring.contains_key(&pinned)
                || self.is_cooling_down(pinned, now)
            {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("pinned ONU-ID {pinned} already occupied or cooling down"),
                ));
            }
            return Ok(pinned);
        }
        (0..=MAX_ONU_ID)
            .find(|id| {
                !self.slots.contains_key(id)
                    && !self.retiring.contains_key(id)
                    && !self.is_cooling_down(*id, now)
                    && !self.onu_pins.values().any(|reserved| reserved == id)
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    format!(
                        "ONU-ID pool exhausted ({} cooling down)",
                        self.cooldown_count(now)
                    ),
                )
            })
    }

    /// Register a newly discovered SN, re-arm an `O4Ranging` slot that fell back
    /// to `O3`, or retire a stale `O5Operation` slot when its ONU restarts at `O3`.
    /// A restarting O5 ONU gets no new assignment until its old resources are cleared.
    pub fn discover_on_sn(
        &mut self,
        vendor: [u8; 4],
        serial: [u8; 4],
    ) -> io::Result<(Option<OnuSlot>, Option<OnuSlot>)> {
        self.require_allocation_allowed()?;
        self.expire_cooldowns(Instant::now());
        if self
            .retiring
            .values()
            .any(|slot| slot.vendor == vendor && slot.serial == serial)
        {
            return Ok((None, None));
        }
        let existing = self
            .slots
            .iter()
            .find(|(_, slot)| slot.vendor == vendor && slot.serial == serial)
            .map(|(&id, slot)| (id, slot.epoch, slot.state));
        match existing {
            None => Ok((Some(self.discover(vendor, serial)?.clone()), None)),
            Some((id, _, OnuState::O3SerialNumber)) => Ok((Some(self.slots[&id].clone()), None)),
            Some((id, _, OnuState::O1Initial | OnuState::O2Standby | OnuState::O4Ranging)) => {
                let slot = self.slots.get_mut(&id).expect("checked present");
                slot.state = OnuState::O3SerialNumber;
                slot.eq_delay = None;
                slot.o4_attempts = 0;
                Ok((Some(slot.clone()), None))
            }
            Some((
                id,
                epoch,
                OnuState::O5Operation | OnuState::O6IntermittentLODS | OnuState::O7EmergencyStop,
            )) => Ok((None, Some(self.begin_retirement(id, epoch)?))),
        }
    }

    /// Register a newly discovered SN (or return the existing active slot).
    pub fn discover(&mut self, vendor: [u8; 4], serial: [u8; 4]) -> io::Result<&OnuSlot> {
        if let Some((&id, _)) = self
            .slots
            .iter()
            .find(|(_, slot)| slot.vendor == vendor && slot.serial == serial)
        {
            return Ok(&self.slots[&id]);
        }
        let onu_id = self.allocate_onu_id(vendor, serial)?;
        let epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.wrapping_add(1).max(1);
        let slot = OnuSlot {
            onu_id,
            epoch,
            vendor,
            serial,
            state: OnuState::O3SerialNumber,
            eq_delay: None,
            // G.984.3 default OMCC port-ID equals assigned ONU-ID.
            omcc_gem: u16::from(onu_id),
            o4_attempts: 0,
        };
        self.slots.insert(onu_id, slot);
        Ok(&self.slots[&onu_id])
    }

    pub fn get(&self, onu_id: u8) -> Option<&OnuSlot> {
        self.slots.get(&onu_id)
    }

    pub fn epoch_of(&self, onu_id: u8) -> Option<u64> {
        self.slots.get(&onu_id).map(|slot| slot.epoch)
    }

    /// Advance an ONU to `O4Ranging` after sending `Assign_ONU-ID`.
    pub fn mark_assigned(&mut self, onu_id: u8, epoch: u64) -> io::Result<()> {
        let slot = self.slot_checked_mut(onu_id, epoch)?;
        if slot.state == OnuState::O3SerialNumber {
            slot.state = OnuState::O4Ranging;
            slot.o4_attempts = 0;
        }
        Ok(())
    }

    /// Record a missed ranging window for an `O4Ranging` slot. Retires and
    /// returns the slot once `MAX_O4_RANGING_ATTEMPTS` is reached.
    pub fn note_ranging_miss(&mut self, onu_id: u8, epoch: u64) -> io::Result<Option<OnuSlot>> {
        let expired = {
            let slot = self.slot_checked_mut(onu_id, epoch)?;
            if slot.state != OnuState::O4Ranging {
                return Ok(None);
            }
            slot.o4_attempts = slot.o4_attempts.saturating_add(1);
            slot.o4_attempts >= MAX_O4_RANGING_ATTEMPTS
        };
        if expired {
            Ok(Some(self.begin_retirement(onu_id, epoch)?))
        } else {
            Ok(None)
        }
    }

    /// Record equalization delay and advance an ONU to `O5Operation`.
    pub fn mark_ranged(&mut self, onu_id: u8, epoch: u64, eq_delay: u32) -> io::Result<()> {
        let slot = self.slot_checked_mut(onu_id, epoch)?;
        if !matches!(slot.state, OnuState::O4Ranging | OnuState::O5Operation) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot range ONU before Assign_ONU-ID",
            ));
        }
        slot.eq_delay = Some(eq_delay);
        slot.o4_attempts = 0;
        slot.state = OnuState::O5Operation;
        Ok(())
    }

    /// Retire an ONU-ID only if the caller holds its current epoch.
    pub fn retire(&mut self, onu_id: u8, epoch: u64) -> io::Result<OnuSlot> {
        let _ = self.slot_checked_mut(onu_id, epoch)?;
        Ok(self.slots.remove(&onu_id).expect("checked present"))
    }

    pub fn begin_retirement(&mut self, onu_id: u8, epoch: u64) -> io::Result<OnuSlot> {
        let slot = self.retire(onu_id, epoch)?;
        self.retiring.insert(onu_id, slot.clone());
        Ok(slot)
    }

    pub fn retiring_slots(&self) -> impl Iterator<Item = &OnuSlot> {
        self.retiring.values()
    }

    pub(super) fn set_cooldown(&mut self, onu_id: u8, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let until = Instant::now() + duration;
        self.cooldown_until
            .entry(onu_id)
            .and_modify(|existing| *existing = (*existing).max(until))
            .or_insert(until);
    }

    pub(super) fn expire_cooldowns(&mut self, now: Instant) {
        self.cooldown_until.retain(|_, until| *until > now);
    }

    pub(super) fn is_cooling_down(&self, onu_id: u8, now: Instant) -> bool {
        self.cooldown_until
            .get(&onu_id)
            .is_some_and(|&until| until > now)
    }

    pub(super) fn cooldown_count(&self, now: Instant) -> usize {
        self.cooldown_until
            .values()
            .filter(|&&until| until > now)
            .count()
    }

    pub fn finish_retirement(&mut self, onu_id: u8, epoch: u64) {
        if self
            .retiring
            .get(&onu_id)
            .is_some_and(|slot| slot.epoch == epoch)
        {
            self.retiring.remove(&onu_id);
        }
    }

    fn slot_checked_mut(&mut self, onu_id: u8, epoch: u64) -> io::Result<&mut OnuSlot> {
        let slot = self
            .slots
            .get_mut(&onu_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "ONU-ID not registered"))?;
        if slot.epoch != epoch {
            return Err(io::Error::new(
                io::ErrorKind::StaleNetworkFileHandle,
                "stale ONU registration epoch",
            ));
        }
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_tracks_epochs_and_masks_serial_numbers() {
        let mut reg = OnuRegistry::new();
        let vendor = *b"TEST";
        let serial = [0x11, 0x22, 0x33, 0x44];
        let slot = reg.discover(vendor, serial).unwrap().clone();
        assert_eq!(slot.onu_id, 0);
        assert_eq!(slot.epoch, 1);
        assert_eq!(slot.state, OnuState::O3SerialNumber);
        assert_eq!(slot.masked_sn(), "TEST****3344");
        assert_eq!(slot.omcc_gem, 0);

        // Rediscovering same SN returns existing slot without bumping epoch.
        assert_eq!(reg.discover(vendor, serial).unwrap().epoch, 1);

        // Cannot range before Assign_ONU-ID.
        assert!(reg.mark_ranged(0, 1, 100).is_err());

        reg.mark_assigned(0, 1).unwrap();
        reg.mark_ranged(0, 1, 250).unwrap();
        assert_eq!(reg.get(0).unwrap().state, OnuState::O5Operation);
        assert_eq!(reg.get(0).unwrap().eq_delay, Some(250));

        // Stale epoch cannot retire.
        assert!(reg.retire(0, 99).is_err());
        reg.retire(0, 1).unwrap();

        // Reusing ONU-ID 0 yields a strictly newer epoch.
        let next = reg.discover(vendor, serial).unwrap();
        assert_eq!(next.onu_id, 0);
        assert_eq!(next.epoch, 2);

        // O4 ranging fallback resets to O3 for re-assignment without changing epoch.
        reg.mark_assigned(0, 2).unwrap();
        let (rearmed, retired) = reg.discover_on_sn(vendor, serial).unwrap();
        let rearmed = rearmed.unwrap();
        assert_eq!(rearmed.state, OnuState::O3SerialNumber);
        assert_eq!(rearmed.epoch, 2);
        assert!(retired.is_none());

        // Rediscovery invalidates the old epoch before a new assignment is possible.
        reg.mark_assigned(0, 2).unwrap();
        reg.mark_ranged(0, 2, 123).unwrap();
        let (fresh, retired) = reg.discover_on_sn(vendor, serial).unwrap();
        assert!(fresh.is_none());
        assert_eq!(retired.unwrap().epoch, 2);
        assert_eq!(reg.discover_on_sn(vendor, serial).unwrap(), (None, None));
        reg.finish_retirement(0, 2);
        let fresh = reg.discover_on_sn(vendor, serial).unwrap().0.unwrap();
        assert_eq!(fresh.onu_id, 0);
        assert_eq!(fresh.epoch, 3);
        assert_eq!(fresh.state, OnuState::O3SerialNumber);

        // Repeated missed ranging windows retire a stuck O4 slot cleanly.
        reg.mark_assigned(0, 3).unwrap();
        for _ in 0..(MAX_O4_RANGING_ATTEMPTS - 1) {
            assert!(reg.note_ranging_miss(0, 3).unwrap().is_none());
        }
        let expired = reg.note_ranging_miss(0, 3).unwrap().unwrap();
        assert_eq!(expired.onu_id, 0);
        assert_eq!(expired.epoch, 3);
        assert!(reg.get(0).is_none());
    }

    #[test]
    fn registry_enforces_onu_pins_and_blocked_allocation() {
        let mut reg = OnuRegistry::new();
        let pinned_vendor = *b"HWTC";
        let pinned_sn = [0x01, 0x02, 0x03, 0x04];
        let free_vendor = *b"STAR";
        let free_sn = [0xaa, 0xbb, 0xcc, 0xdd];
        let canonical = format_sn(pinned_vendor, pinned_sn);

        reg.set_onu_pins(BTreeMap::from([(canonical.to_ascii_lowercase(), 2)]));

        // Unpinned ONU skips reserved slot 2 and takes slot 0.
        let free = reg.discover(free_vendor, free_sn).unwrap().clone();
        assert_eq!(free.onu_id, 0);

        // Pinned ONU gets reserved slot 2 directly.
        let pinned = reg.discover(pinned_vendor, pinned_sn).unwrap().clone();
        assert_eq!(pinned.onu_id, 2);

        // Re-discovering pinned O5 ONU retires old epoch and reuses pinned slot 2.
        reg.mark_assigned(2, pinned.epoch).unwrap();
        reg.mark_ranged(2, pinned.epoch, 100).unwrap();
        let (fresh, retired) = reg.discover_on_sn(pinned_vendor, pinned_sn).unwrap();
        assert!(fresh.is_none());
        assert_eq!(retired.unwrap().epoch, pinned.epoch);
        reg.finish_retirement(2, pinned.epoch);
        let fresh = reg
            .discover_on_sn(pinned_vendor, pinned_sn)
            .unwrap()
            .0
            .unwrap();
        assert_eq!(fresh.onu_id, 2);
        assert!(fresh.epoch > pinned.epoch);

        // Out-of-range pin fails closed instead of silently picking another slot.
        let bad_vendor = *b"SCTY";
        let bad_sn = [0x10, 0x20, 0x30, 0x40];
        reg.set_onu_pins(BTreeMap::from([(format_sn(bad_vendor, bad_sn), 16)]));
        assert_eq!(
            reg.discover(bad_vendor, bad_sn).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        // Blocked allocation refuses all new discoveries.
        reg.set_allocation_blocked(Some("duplicate pin".into()));
        let other_vendor = *b"ZTEG";
        let other_sn = [0x55, 0x66, 0x77, 0x88];
        assert_eq!(
            reg.discover(other_vendor, other_sn).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
