// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Epoch-bound OMCI transport and unified business provisioning transaction
//! for ZTE ZX279201.

use super::{ensure_runtime, Zx201Runtime};
use crate::{
    platform::{
        business_tx::{AllocPreparation, BusinessTransaction, BusinessTxState, GrantFloorEffect},
        context::ChannelGuard,
        zte_zx279201::state::OnuRegistry,
    },
    pon_engine::{omci::session::OmciTransport, ploam::PloamFrame},
};
use std::{io, sync::Arc};

pub(crate) struct Zx201ChannelGuard;

impl ChannelGuard for Zx201ChannelGuard {}

/// ZX201 business provisioning transaction backed by the shared [`BusinessTxState`].
///
/// Preparing sends the standard `Assign_Alloc-ID` PLOAM; committing enables
/// local T-CONT/GEM forwarding; dropping an uncommitted mutation restores the
/// pre-transaction forwarding state while the registration epoch is still valid.
pub(crate) struct Zx201BusinessTransaction {
    rt: Arc<Zx201Runtime>,
    onu_id: u8,
    epoch: u64,
    state: BusinessTxState,
    saved_business: Option<bool>,
}

impl Zx201BusinessTransaction {
    pub(crate) fn open(onu_id: u8, epoch: Option<u64>) -> io::Result<Self> {
        let rt = ensure_runtime()?;
        Self::open_with_runtime(rt, onu_id, epoch)
    }

    pub(crate) fn open_with_runtime(
        rt: Arc<Zx201Runtime>,
        onu_id: u8,
        epoch: Option<u64>,
    ) -> io::Result<Self> {
        let actual_epoch = rt.ensure_epoch(onu_id, epoch)?;
        Ok(Self {
            rt,
            onu_id,
            epoch: actual_epoch,
            state: BusinessTxState::new(),
            saved_business: None,
        })
    }
}

impl BusinessTransaction for Zx201BusinessTransaction {
    fn prepare_business_alloc(&mut self) -> io::Result<AllocPreparation> {
        let rt = Arc::clone(&self.rt);
        let onu_id = self.onu_id;
        let epoch = self.epoch;
        self.state.prepare_once(|| {
            rt.prepare_business_alloc_for_epoch(onu_id, Some(epoch))?;
            Ok(AllocPreparation::SoftwarePloamSent)
        })
    }

    fn configure_grant_floors(
        &mut self,
        _management: Option<u16>,
        _business: Option<u16>,
    ) -> io::Result<GrantFloorEffect> {
        // ZX201 exposes boolean business forwarding, not numeric byte grant floors.
        self.rt.ensure_epoch(self.onu_id, Some(self.epoch))?;
        Ok(GrantFloorEffect::UnsupportedByPlatform)
    }

    fn commit(&mut self) -> io::Result<()> {
        let rt = Arc::clone(&self.rt);
        let onu_id = self.onu_id;
        let epoch = self.epoch;
        let saved = &mut self.saved_business;
        self.state.commit_once(|| {
            *saved = Some(rt.business_enabled_for_epoch(onu_id, Some(epoch))?);
            rt.commit_business_for_epoch(onu_id, Some(epoch))
        })
    }
}

impl Drop for Zx201BusinessTransaction {
    fn drop(&mut self) {
        if !self.state.needs_snapshot_restore() {
            return;
        }
        self.state.mark_rolled_back();
        if let Some(previous) = self.saved_business.take() {
            let _ = self
                .rt
                .restore_business_for_epoch(self.onu_id, Some(self.epoch), previous);
        }
    }
}

pub(super) fn check_epoch(
    registry: &OnuRegistry,
    onu_id: u8,
    expected: Option<u64>,
) -> io::Result<u64> {
    crate::platform::slot_epoch::validate_epoch(registry.epoch_of(onu_id), expected)
}

pub(crate) fn open_epoch(onu_id: u8, expected: Option<u64>) -> io::Result<u64> {
    let rt = ensure_runtime()?;
    rt.ensure_epoch(onu_id, expected)
}

pub(crate) fn open_transport(onu_id: u8, epoch: Option<u64>) -> io::Result<Box<dyn OmciTransport>> {
    let rt = ensure_runtime()?;
    // Keep the slot locked until its RX subscription exists; retirement either
    // invalidates this subscription or prevents it from being opened.
    let guard = rt
        .state
        .lock()
        .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?;
    let active_epoch = check_epoch(&guard.registry, onu_id, epoch)?;
    let omcc_tag = guard.registry.get(onu_id).expect("checked epoch").omcc_gem;
    rt.hw.open_omci_transport(omcc_tag, active_epoch)
}

pub(crate) fn send_ploam(frame: &PloamFrame, epoch: Option<u64>) -> io::Result<()> {
    ensure_runtime()?.send_ploam(frame, epoch)
}

pub(crate) fn revoke_business_for_epoch(onu_id: u8, epoch: Option<u64>) -> io::Result<()> {
    let rt = ensure_runtime()?;
    rt.restore_business_for_epoch(onu_id, epoch, false)
}
