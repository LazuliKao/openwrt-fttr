// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Real `/dev/zx279201` hardware implementation and precondition validation.

use super::{
    abi::{self as zx279201, Zx279201},
    rx::RxDispatcher,
};
use crate::platform::zte_zx279201::{
    driver::{OpenedDriver, PonHardware},
    fpp,
    profile::{self, LinkProfile, PonMode},
};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) struct RealZx201Hardware {
    chip_id: u32,
    rx: Arc<RxDispatcher>,
    saved: Mutex<Option<fpp::SavedGponMacState>>,
}

impl RealZx201Hardware {
    fn device(&self) -> &Zx279201 {
        self.rx.device()
    }

    fn validate_native_gpon_chip(&self) -> io::Result<()> {
        let current = self.device().reg_read(fpp::REG_CHIP_ID)?;
        if current != self.chip_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ZX279201 chip ID changed after profile selection: {:#010x} -> {current:#010x}",
                    self.chip_id
                ),
            ));
        }
        Ok(())
    }

    fn verify_tx_gates(&self, enabled: bool) -> io::Result<()> {
        let opt = self.device().reg_read(fpp::REG_OPT_TX_DIS)?;
        let dtx = self.device().reg_read(fpp::REG_DTX_TX_CFG)?;
        let (want_opt, want_dtx) = if enabled { (0, 2) } else { (1, 1) };
        if opt & 1 != want_opt || dtx & 3 != want_dtx {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ZX279201 TX gate readback mismatch: enabled={enabled}, opt=0x{opt:08x}, dtx=0x{dtx:08x}"),
            ));
        }
        Ok(())
    }
}

pub(super) fn open() -> io::Result<OpenedDriver> {
    let board = fttr_core::platform::zx279201::Board::detect().map_err(io::Error::other)?;
    let rx = RxDispatcher::open()?;
    let info = rx.device().info()?;
    validate_transport(&info)?;
    let chip_id = rx.device().reg_read(fpp::REG_CHIP_ID)?;
    let profile = profile::resolve(board, chip_id, PonMode::Gpon)?;
    eprintln!(
        "zte-zx279201: {} chip_id={chip_id:#010x} selected profile={}",
        board.name(),
        profile.name
    );
    let hardware: Arc<dyn PonHardware> = Arc::new(RealZx201Hardware {
        chip_id,
        rx,
        saved: Mutex::new(None),
    });
    Ok(OpenedDriver { profile, hardware })
}

impl PonHardware for RealZx201Hardware {
    fn validate_hardware(&self) -> io::Result<()> {
        let info = self.device().info()?;
        let snap = fpp::MacSnapshot::read(self.device())?;
        validate_preconditions(&info, &snap)?;
        self.validate_native_gpon_chip()
    }

    fn claim_exclusive_rx(&self) -> io::Result<()> {
        self.device().claim()
    }

    fn flush_business_gem(&self, gem: u16) -> io::Result<()> {
        self.device().flush_gem(gem)
    }

    fn prepare_optics(&self) -> io::Result<()> {
        self.validate_native_gpon_chip()?;
        super::super::optics::ensure_initialized_from_factory().map(|_| ())
    }

    fn init_mac_native(&self, profile: &LinkProfile) -> io::Result<()> {
        self.validate_native_gpon_chip()?;
        let mut guard = self
            .saved
            .lock()
            .map_err(|_| io::Error::other("saved MAC state lock poisoned"))?;
        if guard.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "MAC rollback is pending",
            ));
        }
        let saved = guard.insert(fpp::capture_gpon_init_state(self.device(), profile)?);
        fpp::configure_gpon_mac(self.device(), saved, profile)?;
        // Reserved mini-OLT entries are never restored to a prior owner's
        // forwarding state. Scrub them while TX is parked, including after
        // an earlier owner exited before retiring its slots.
        for id in 0..crate::platform::zte_zx279201::ONU_COUNT as u8 {
            let omcc = u16::from(id);
            let data = fpp::GPON_ALLOC_ID_DATA_BASE + omcc;
            for gem in [omcc, data] {
                self.set_gem_dest(gem, fpp::URSM_DEST_DROP)?;
                self.set_urx_tcont_entry(gem, id, false)?;
            }
            self.flush_business_gem(data)?;
        }
        Ok(())
    }

    fn restore_mac(&self) -> io::Result<()> {
        let mut saved = self
            .saved
            .lock()
            .map_err(|_| io::Error::other("saved MAC state lock poisoned"))?;
        if let Some(snapshot) = saved.as_ref() {
            snapshot.restore_checked(self.device())?;
            self.verify_tx_gates(false)?;
            *saved = None;
        }
        Ok(())
    }

    fn set_laser_enabled(&self, enabled: bool) -> io::Result<()> {
        fpp::set_laser_enabled(self.device(), enabled)?;
        self.verify_tx_gates(enabled)
    }

    fn read_laser_enabled(&self) -> io::Result<bool> {
        let tx_dis = self.device().reg_read(fpp::REG_OPT_TX_DIS)?;
        let dtx = fpp::DtxTxCfg(self.device().reg_read(fpp::REG_DTX_TX_CFG)?);
        Ok((tx_dis & 1) == 0 && dtx.tx_enabled() && !dtx.pondis_soft())
    }

    fn read_dtx_tx_cfg(&self) -> io::Result<u32> {
        self.device().reg_read(fpp::REG_DTX_TX_CFG)
    }

    fn send_ploamd(
        &self,
        onu_id: u8,
        msg_id: u8,
        payload: &[u8; 10],
        repeats: u8,
    ) -> io::Result<u32> {
        fpp::send_ploamd(self.device(), onu_id, msg_id, payload, repeats)
    }

    fn send_extended_burst_length(&self, onu_id: u8, pre: u8, ranged: u8) -> io::Result<u32> {
        fpp::send_extended_burst_length(self.device(), onu_id, pre, ranged)
    }

    fn send_configure_port_id(&self, onu_id: u8, gem_port: u16, activate: bool) -> io::Result<u32> {
        fpp::send_configure_port_id(self.device(), onu_id, gem_port, activate)
    }

    fn send_assign_alloc_id(&self, onu_id: u8, alloc_id: u16) -> io::Result<u32> {
        fpp::send_assign_alloc_id(self.device(), onu_id, alloc_id)
    }

    fn set_urx_tcont_entry(&self, alloc_id: u16, onu_id: u8, enable: bool) -> io::Result<()> {
        fpp::set_urx_tcont_entry(self.device(), alloc_id, onu_id, enable)
    }

    fn set_gem_dest(&self, gem_id: u16, dest: u8) -> io::Result<()> {
        fpp::set_gem_dest(self.device(), gem_id, dest)
    }

    fn dba_commit_gpon_bwmap(&self, entries: &[(u32, u32)], cycles: u16) -> io::Result<u8> {
        fpp::dba_commit_gpon_bwmap(self.device(), entries, cycles)
    }

    fn wait_bwmap_switch(&self) -> io::Result<()> {
        fpp::dba_wait_switch_done(self.device(), Duration::from_millis(50))
    }

    fn reset_idle_bwmap(&self) -> io::Result<()> {
        fpp::dba_init_idle_maps(self.device())
    }

    fn poll_ploamu(&self) -> io::Result<Option<fpp::PloamuEntry>> {
        fpp::poll_ploamu(self.device())
    }

    fn read_onu_alarm_word(&self, onu_id: u8) -> io::Result<u32> {
        fpp::read_onu_alarm_word(self.device(), onu_id)
    }

    fn open_omci_transport(
        &self,
        omcc_gem: u16,
        epoch: u64,
    ) -> io::Result<Box<dyn crate::pon_engine::omci::session::OmciTransport>> {
        Ok(Box::new(super::omci::Zx201OmciTransport::open_epoch(
            &self.rx, omcc_gem, epoch,
        )?))
    }

    fn retire_omci_route(&self, omcc_gem: u16, epoch: u64) {
        self.rx.retire(zx279201::TPID_OMCI, omcc_gem, Some(epoch));
    }
}

/// Verify `/dev/zx279201` readiness, idle PON and private TPIDs after claim
/// and before configuring the MAC.
pub(crate) fn validate_preconditions(
    info: &zx279201::Info,
    snap: &fpp::MacSnapshot,
) -> io::Result<()> {
    validate_transport(info)?;
    if info.rx_queued != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "/dev/zx279201 RX FIFO not empty ({} queued); refusing to start",
                info.rx_queued
            ),
        ));
    }
    validate_idle_mac(snap)
}

pub(crate) fn validate_transport(info: &zx279201::Info) -> io::Result<()> {
    let required = zx279201::FLAG_TRANSPORT_READY | zx279201::FLAG_DATAPATH_READY;
    if info.version != zx279201::UAPI_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "unsupported /dev/zx279201 ABI version {} (expected {})",
                info.version,
                zx279201::UAPI_VERSION
            ),
        ));
    }
    if info.flags & required != required {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            format!(
                "/dev/zx279201 datapath not ready: flags=0x{:x} (need 0x{required:x})",
                info.flags
            ),
        ));
    }
    Ok(())
}

fn validate_idle_mac(snap: &fpp::MacSnapshot) -> io::Result<()> {
    if !snap.dtx_tx_cfg.pondis_soft() || snap.dtx_tx_cfg.tx_enabled() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "ZX201 PON TX not idle (dtx_tx_cfg=0x{:08x}); refusing to take ownership",
                snap.dtx_tx_cfg.0
            ),
        ));
    }
    // Refuse an in-flight bank switch. A stale CBAE with PON TX already idle is cleared
    // unconditionally during `dba_init_idle_maps`.
    if snap.dba_cbac & fpp::DBA_CBAC_SWOVR != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "ZX201 DBA bank switch in progress (dba_cbac=0x{:08x}); refusing to take ownership",
                snap.dba_cbac
            ),
        ));
    }
    if snap.omci_tpid != u32::from(zx279201::TPID_OMCI)
        || snap.eth_tpid != u32::from(zx279201::TPID_ETH)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unexpected ZX201 private TPIDs: omci=0x{:04x} eth=0x{:04x}",
                snap.omci_tpid, snap.eth_tpid
            ),
        ));
    }
    Ok(())
}
