// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! GPON MAC lifecycle (save/restore/init/laser), DTX probe, and OMCI CPU-packet codec.

use super::super::profile::{self, LinkProfile, PonMode, Rx};
use super::FppRegIo;
use super::{
    bus::{
        pack_ploamd, ploamd_trigger, require_ploamd_idle, send_ploamd_locked, set_urx_tcont_entry,
        urx_ind_read, urx_ind_write,
    },
    bwmap::{dba_init_idle_maps, dba_map_state, dba_set_cbae, DbaMapState},
    regs::*,
    serdes,
};
use fttr_core::platform::zx279201::{Board, TPID_OMCI};
use std::{io, thread, time::Duration};

/// Saved GPON MAC register state for clean laser-off teardown.
#[derive(Clone, Copy, Debug)]
pub struct SavedGponMacState {
    pub dtx_tx_cfg: u32,
    pub rsmcon_0: u32,
    pub mopc_en: u32,
    pub rxcfg: u32,
    pub trdis: u32,
    pub standard_rx: Option<StandardRxState>,
    pub del_cfg0: u32,
    pub del_cfg1: u32,
    pub hunt_time: u32,
    pub win_cfg: u32,
    pub ponrst: u32,
    pub urx_pon_201: u32,
    pub urx_opt_rstcfg: u32,
    pub urx_bcdr_rstcfg: u32,
    pub urx_bcdr_setcfg: u32,
    pub desp_in_fifo_gap: u32,
    pub rogue_cfg0: u32,
    pub opt_ctrl_cfg: u32,
    pub giant_frame_en: u32,
    pub dba_ploam_ctrl: u32,
    pub dba_tmctrl: u32,
    pub opt_tx_dis: u32,
    pub dba_state: DbaMapState,
    pub xgpon_sel: u32,
    pub tcont_fe: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct StandardRxState {
    alarm: u32,
    crc_filter: u32,
    pon_power_polarity: u32,
}

impl SavedGponMacState {
    pub fn capture(dev: &impl FppRegIo) -> io::Result<Self> {
        Ok(Self {
            dtx_tx_cfg: dev.reg_read(REG_DTX_TX_CFG)?,
            rsmcon_0: dev.reg_read(REG_RSMCON_0_G_FPP)?,
            mopc_en: dev.reg_read(REG_MOPC_EN)?,
            rxcfg: dev.reg_read(REG_URX_RXCFG)?,
            trdis: dev.reg_read(REG_URX_TRDIS)?,
            standard_rx: None,
            del_cfg0: dev.reg_read(REG_URX_DEL_CFG0)?,
            del_cfg1: dev.reg_read(REG_URX_DEL_CFG1)?,
            hunt_time: dev.reg_read(REG_URX_HUNT_TIME)?,
            win_cfg: dev.reg_read(REG_URX_WIN_CFG)?,
            ponrst: dev.reg_read(REG_URX_PONRST)?,
            urx_pon_201: dev.reg_read(REG_URX_PON_201)?,
            urx_opt_rstcfg: dev.reg_read(REG_URX_OPT_RSTCFG)?,
            urx_bcdr_rstcfg: dev.reg_read(REG_URX_BCDR_RSTCFG)?,
            urx_bcdr_setcfg: dev.reg_read(REG_URX_BCDR_SETCFG)?,
            desp_in_fifo_gap: dev.reg_read(REG_DESP_IN_FIFO_GAP)?,
            rogue_cfg0: dev.reg_read(REG_ROGUE_CFG0)?,
            opt_ctrl_cfg: dev.reg_read(REG_OPT_CTRL_CFG)?,
            giant_frame_en: dev.reg_read(REG_GIANT_FRAME_EN)?,
            dba_ploam_ctrl: dev.reg_read(REG_DBA_PLOAM_CTRL)?,
            dba_tmctrl: dev.reg_read(REG_DBA_TMCTRL)?,
            opt_tx_dis: dev.reg_read(REG_OPT_TX_DIS)?,
            dba_state: dba_map_state(dev)?,
            xgpon_sel: dev.reg_read(REG_GREG_XGPON_SEL)?,
            tcont_fe: urx_ind_read(dev, URX_TCONT_MEM_ID, GPON_ALLOC_ID_SN.into())?,
        })
    }

    pub fn restore(&self, dev: &impl FppRegIo) {
        if let Err(err) = self.restore_checked(dev) {
            eprintln!("zte-zx279201: register restore reported error: {err}");
        }
    }

    /// Restore saved GPON MAC state with laser forced OFF, returning any errors.
    pub fn restore_checked(&self, dev: &impl FppRegIo) -> io::Result<()> {
        let mut errors = Vec::new();
        let mut step = |label: &str, res: io::Result<()>| {
            if let Err(err) = res {
                errors.push(format!("{label}: {err}"));
            }
        };
        step("dba_cbae_off", dba_set_cbae(dev, false));
        step(
            "dba_cycmapa_g",
            dev.reg_write(REG_DBA_CYCMAPA_G, self.dba_state.cycle_a),
        );
        step(
            "dba_cycmapb_g",
            dev.reg_write(REG_DBA_CYCMAPB_G, self.dba_state.cycle_b),
        );
        // Leave CBAE=0 (fail-closed with laser forced OFF) and do not write RO cbardy_g or swovr.
        step(
            "opt_tx_dis",
            dev.reg_write(REG_OPT_TX_DIS, self.opt_tx_dis | 1),
        );
        step(
            "tcont_fe",
            urx_ind_write(
                dev,
                URX_TCONT_MEM_ID,
                GPON_ALLOC_ID_SN.into(),
                self.tcont_fe,
            ),
        );
        step("dba_tmctrl", dev.reg_write(REG_DBA_TMCTRL, self.dba_tmctrl));
        step(
            "dba_ploam_ctrl",
            dev.reg_write(REG_DBA_PLOAM_CTRL, self.dba_ploam_ctrl),
        );
        step("urx_ponrst", dev.reg_write(REG_URX_PONRST, self.ponrst));
        if self.standard_rx.is_none() {
            step(
                "urx_bcdr_setcfg",
                dev.reg_write(REG_URX_BCDR_SETCFG, self.urx_bcdr_setcfg),
            );
            step(
                "urx_bcdr_rstcfg",
                dev.reg_write(REG_URX_BCDR_RSTCFG, self.urx_bcdr_rstcfg),
            );
            step(
                "urx_opt_rstcfg",
                dev.reg_write(REG_URX_OPT_RSTCFG, self.urx_opt_rstcfg),
            );
            step(
                "urx_pon_201",
                dev.reg_write(REG_URX_PON_201, self.urx_pon_201),
            );
            step(
                "urx_del_cfg1",
                dev.reg_write(REG_URX_DEL_CFG1, self.del_cfg1),
            );
            step(
                "opt_ctrl_cfg",
                dev.reg_write(REG_OPT_CTRL_CFG, self.opt_ctrl_cfg),
            );
        }
        step("urx_win_cfg", dev.reg_write(REG_URX_WIN_CFG, self.win_cfg));
        step("rogue_cfg0", dev.reg_write(REG_ROGUE_CFG0, self.rogue_cfg0));
        step("urx_rxcfg", dev.reg_write(REG_URX_RXCFG, self.rxcfg));
        step("urx_trdis", dev.reg_write(REG_URX_TRDIS, self.trdis));
        if let Some(rx) = self.standard_rx {
            step("urx_alarmcfg", dev.reg_write(REG_URX_ALARMCFG, rx.alarm));
            step(
                "urx_crc_filter",
                update_reg_bits(dev, REG_URX_PLOAM_CRC_FILTER, 1, rx.crc_filter),
            );
            step(
                "urx_pon_power",
                update_reg_bits(dev, REG_URX_PON_POWER, 1 << 30, rx.pon_power_polarity),
            );
        }
        step(
            "urx_hunt_time",
            dev.reg_write(REG_URX_HUNT_TIME, self.hunt_time),
        );
        step(
            "urx_del_cfg0",
            dev.reg_write(REG_URX_DEL_CFG0, self.del_cfg0),
        );
        step(
            "desp_in_fifo_gap",
            dev.reg_write(REG_DESP_IN_FIFO_GAP, self.desp_in_fifo_gap),
        );
        step(
            "giant_frame_en",
            dev.reg_write(REG_GIANT_FRAME_EN, self.giant_frame_en),
        );
        step(
            "xgpon_sel",
            dev.reg_write(REG_GREG_XGPON_SEL, self.xgpon_sel),
        );
        step(
            "dtx_tx_cfg",
            dev.reg_write(
                REG_DTX_TX_CFG,
                (self.dtx_tx_cfg & !DtxTxCfg::BIT_TXEN) | DtxTxCfg::BIT_PONDIS_SOFT,
            ),
        );
        step("mopc_en", dev.reg_write(REG_MOPC_EN, self.mopc_en));
        step("rsmcon_0", dev.reg_write(REG_RSMCON_0_G_FPP, self.rsmcon_0));
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }
}

/// Enable or disable the downlink 1490nm laser without touching `chip201_gpio 6`.
pub fn set_laser_enabled(dev: &impl FppRegIo, enabled: bool) -> io::Result<()> {
    let tx_dis = dev.reg_read(REG_OPT_TX_DIS)?;
    let dtx = dev.reg_read(REG_DTX_TX_CFG)?;
    if enabled {
        dev.reg_write(REG_OPT_TX_DIS, tx_dis & !1)?;
        dev.reg_write(
            REG_DTX_TX_CFG,
            (dtx | DtxTxCfg::BIT_ORDER | DtxTxCfg::BIT_SCREN | DtxTxCfg::BIT_TXEN)
                & !DtxTxCfg::BIT_PONDIS_SOFT,
        )
    } else {
        dev.reg_write(REG_OPT_TX_DIS, tx_dis | 1)?;
        dev.reg_write(
            REG_DTX_TX_CFG,
            (dtx & !DtxTxCfg::BIT_TXEN) | DtxTxCfg::BIT_PONDIS_SOFT,
        )
    }
}

fn standard_gpon_rxcfg(current: u32) -> u32 {
    // Standard GPON RX config for the 0xFFFF chip revision.
    // Preserve nmplm_staen, hecrtl_filt_cfg, up_sync_tag_dis and reserved bits.
    const MASK: u32 = (1 << 8) | (1 << 7) | 0x0f;
    (current & !MASK) | 0x010c
}

fn update_reg_bits(dev: &impl FppRegIo, reg: u32, mask: u32, value: u32) -> io::Result<()> {
    let current = dev.reg_read(reg)?;
    dev.reg_write(reg, (current & !mask) | (value & mask))
}

/// Initialize native GPON (1.244G upstream) for the detected board, with TX off.
pub fn init_gpon_mac_native(dev: &impl FppRegIo) -> io::Result<SavedGponMacState> {
    let board = Board::detect().map_err(io::Error::other)?;
    let profile = profile::resolve(board, dev.reg_read(REG_CHIP_ID)?, PonMode::Gpon)?;
    init_gpon_mac_with_profile(dev, profile)
}

pub(in crate::platform::zte_zx279201) fn init_gpon_mac_with_profile(
    dev: &impl FppRegIo,
    profile: &LinkProfile,
) -> io::Result<SavedGponMacState> {
    let saved = capture_gpon_init_state(dev, profile)?;
    if let Err(err) = configure_gpon_mac(dev, &saved, profile) {
        return match saved.restore_checked(dev) {
            Ok(()) => Err(err),
            Err(cleanup) => Err(io::Error::new(
                err.kind(),
                format!("{err}; MAC cleanup: {cleanup}"),
            )),
        };
    }
    Ok(saved)
}

pub(in crate::platform::zte_zx279201) fn capture_gpon_init_state(
    dev: &impl FppRegIo,
    profile: &LinkProfile,
) -> io::Result<SavedGponMacState> {
    let mut saved = SavedGponMacState::capture(dev)?;
    if profile.rx == Rx::StandardFfff {
        saved.standard_rx = Some(StandardRxState {
            alarm: dev.reg_read(REG_URX_ALARMCFG)?,
            crc_filter: dev.reg_read(REG_URX_PLOAM_CRC_FILTER)?,
            pon_power_polarity: dev.reg_read(REG_URX_PON_POWER)? & (1 << 30),
        });
    }
    Ok(saved)
}

pub(in crate::platform::zte_zx279201) fn configure_gpon_mac(
    dev: &impl FppRegIo,
    saved: &SavedGponMacState,
    profile: &LinkProfile,
) -> io::Result<()> {
    let standard = profile.rx == Rx::StandardFfff;
    set_laser_enabled(dev, false)?;
    serdes::initialize(dev, profile.serdes)?;
    dev.reg_write(REG_GIANT_FRAME_EN, 1)?;
    if !standard {
        // Preserve the legacy AV5 profile's optics behavior.
        dev.reg_write(REG_OPT_CTRL_CFG, 0x0b)?;
    }
    dev.reg_write(REG_ROGUE_CFG0, 0)?;
    configure_gpon_receiver(dev, saved.xgpon_sel, saved.urx_pon_201, profile)?;
    init_gpon_scheduler(dev, saved.desp_in_fifo_gap)?;
    set_laser_enabled(dev, false)
}

/// Program the shared GPON receiver after the backend has established SerDes readiness.
pub(in crate::platform::zte_zx279201) fn configure_gpon_receiver(
    dev: &impl FppRegIo,
    xgpon_sel: u32,
    urx_pon_201: u32,
    profile: &LinkProfile,
) -> io::Result<()> {
    let is_8221 = profile.rx == Rx::Av5_8221;
    let standard = profile.rx == Rx::StandardFfff;
    let xgpon_sel = if is_8221 {
        xgpon_sel & !((1 << 11) | (1 << 10) | GREG_XGPON_SEL_BIT_ORDER_EN)
    } else {
        (xgpon_sel & !((1 << 11) | (1 << 10))) | GREG_XGPON_SEL_BIT_ORDER_EN
    };
    dev.reg_write(REG_GREG_XGPON_SEL, xgpon_sel)?;
    if is_8221 {
        dev.reg_write(REG_URX_WIN_CFG, URX_WIN_CFG_8221)?;
        dev.reg_write(REG_URX_OPT_RSTCFG, URX_OPT_RSTCFG_8221)?;
        dev.reg_write(REG_URX_BCDR_RSTCFG, URX_BCDR_RSTCFG_8221)?;
        dev.reg_write(REG_URX_BCDR_SETCFG, URX_BCDR_SETCFG_8221)?;
        dev.reg_write(REG_URX_PONRST, URX_PONRST_8221)?;
    } else if standard {
        // Standard GPON receiver configuration (non-hybrid, 1x sampling).
        dev.reg_write(REG_URX_ALARMCFG, 0x0344)?;
        update_reg_bits(dev, REG_URX_PLOAM_CRC_FILTER, 1, 1)?;
        dev.reg_write(
            REG_URX_RXCFG,
            standard_gpon_rxcfg(dev.reg_read(REG_URX_RXCFG)?),
        )?;
        dev.reg_write(REG_URX_WIN_CFG, 0x0004_1f1b)?;
        dev.reg_write(REG_URX_PONRST, 0xa62c_9937)?;
        update_reg_bits(dev, REG_URX_PON_POWER, 1 << 30, 1 << 30)?;
        dev.reg_write(REG_URX_HUNT_TIME, URX_HUNT_TIME_FFFF)?;
    } else {
        dev.reg_write(REG_URX_WIN_CFG, URX_WIN_CFG_FFFF)?;
        dev.reg_write(REG_URX_HUNT_TIME, URX_HUNT_TIME_FFFF)?;
        dev.reg_write(REG_URX_PONRST, URX_PONRST_FFFF)?;
    }
    dev.reg_write(REG_URX_TRDIS, u32::from(GPON_TEQD_FRAMES))?;
    if !standard {
        dev.reg_write(
            REG_URX_RXCFG,
            if is_8221 {
                URX_RXCFG_DEFAULT
            } else {
                URX_RXCFG_FFFF
            },
        )?;
    }
    dev.reg_write(REG_URX_DEL_CFG0, URX_DEL_CFG0_1ERR)?;
    if is_8221 {
        dev.reg_write(REG_URX_DEL_CFG1, URX_DEL_CFG0_1ERR)?;
        dev.reg_write(
            REG_URX_PON_201,
            (urx_pon_201 & !URX_PON_201_SN_DUAL_ALLOCID_MASK)
                | URX_PON_201_SYM_MODE_SEL
                | URX_PON_201_SN_DUAL_ALLOCID_VAL,
        )?;
    }
    Ok(())
}

pub(in crate::platform::zte_zx279201) fn init_gpon_scheduler(
    dev: &impl FppRegIo,
    desp_in_fifo_gap: u32,
) -> io::Result<()> {
    dev.reg_write(
        REG_DESP_IN_FIFO_GAP,
        (desp_in_fifo_gap & !0xff) | DESP_IN_AFULL_GAP_DEFAULT,
    )?;
    dba_init_idle_maps(dev)?;
    dev.reg_write(REG_DBA_PLOAM_CTRL, 0x11)?;
    dev.reg_write(REG_DBA_TMCTRL, 0x0002_0000)?;
    set_urx_tcont_entry(dev, GPON_ALLOC_ID_SN, 0xfe, true)?;
    dev.reg_write(REG_RSMCON_0_G_FPP, RSMCON_OMCI_HW_CRC)?;
    dev.reg_write(REG_MOPC_EN, 1)
}

/// `dtx_tx_cfg` (`0x030400`) bitfield helper.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DtxTxCfg(pub u32);

impl DtxTxCfg {
    pub const BIT_PONDIS_SOFT: u32 = 1 << 0;
    pub const BIT_TXEN: u32 = 1 << 1;
    pub const BIT_SCREN: u32 = 1 << 2;
    pub const BIT_FECEN: u32 = 1 << 3;
    pub const BIT_AESEN: u32 = 1 << 4;
    pub const BIT_ORDER: u32 = 1 << 5;

    pub fn pondis_soft(self) -> bool {
        self.0 & Self::BIT_PONDIS_SOFT != 0
    }
    pub fn tx_enabled(self) -> bool {
        self.0 & Self::BIT_TXEN != 0
    }
    pub fn scrambler_enabled(self) -> bool {
        self.0 & Self::BIT_SCREN != 0
    }
    pub fn fec_enabled(self) -> bool {
        self.0 & Self::BIT_FECEN != 0
    }
    pub fn aes_enabled(self) -> bool {
        self.0 & Self::BIT_AESEN != 0
    }
}

/// Read-only snapshot of the ZX279201 GPON MAC and inner trunk status.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MacSnapshot {
    pub top_status: u32,
    pub gpon_init_done: u32,
    pub urx_init_done: u32,
    pub dtx_tx_cfg: DtxTxCfg,
    pub dtx_supercnt: u32,
    pub dtx_psync: u32,
    pub ploamd_ctrl: u32,
    pub dba_cbac: u32,
    pub dba_tmctrl: u32,
    pub dba_cpu_ctrl: u32,
    pub rsmcon_0: u32,
    pub mopc_en: u32,
    pub omci_tpid: u32,
    pub eth_tpid: u32,
    pub pon_serdes_pll: u32,
    pub inner_link: u32,
}

impl MacSnapshot {
    pub fn read(dev: &impl FppRegIo) -> io::Result<Self> {
        Ok(Self {
            top_status: dev.reg_read(REG_TOP_STATUS)?,
            gpon_init_done: dev.reg_read(REG_GPON_INIT_DONE)?,
            urx_init_done: dev.reg_read(REG_URX_INIT_DONE)?,
            dtx_tx_cfg: DtxTxCfg(dev.reg_read(REG_DTX_TX_CFG)?),
            dtx_supercnt: dev.reg_read(REG_DTX_SUPERCNT)?,
            dtx_psync: dev.reg_read(REG_DTX_PSYNC_CFG)?,
            ploamd_ctrl: dev.reg_read(REG_PLOAMD_CTRL)?,
            dba_cbac: dev.reg_read(REG_DBA_CBAC)?,
            dba_tmctrl: dev.reg_read(REG_DBA_TMCTRL)?,
            dba_cpu_ctrl: dev.reg_read(REG_DBA_CPU_CTRL)?,
            rsmcon_0: dev.reg_read(REG_RSMCON_0)?,
            mopc_en: dev.reg_read(REG_MOPC_EN)?,
            omci_tpid: dev.reg_read(REG_OMCI_CFG_TPID)?,
            eth_tpid: dev.reg_read(REG_ETH_CFG_TPID)?,
            pon_serdes_pll: dev.reg_read(REG_PON_SERDES_PLL)?,
            inner_link: dev.reg_read(REG_INNER_LINK)?,
        })
    }

    pub fn psync_ok(self) -> bool {
        self.dtx_psync == GPON_PSYNC_VALUE
    }
}

pub struct DtxProbeResult {
    pub previous_cfg: u32,
    pub active_cfg: u32,
    pub supercnt_before: u32,
    pub supercnt_after: u32,
    pub ploamd_ctrl: u32,
}

/// Exercise only the digital DTX path, then restore its original configuration.
pub fn probe_gpon_dtx(dev: &impl FppRegIo) -> io::Result<DtxProbeResult> {
    dev.with_register_transaction(|| {
        require_ploamd_idle(dev.reg_read(REG_PLOAMD_CTRL)?)?;
        let previous_cfg = dev.reg_read(REG_DTX_TX_CFG)?;
        let target = (previous_cfg | DtxTxCfg::BIT_TXEN) & !DtxTxCfg::BIT_PONDIS_SOFT;
        let result = (|| {
            dev.reg_write(REG_DTX_TX_CFG, target)?;
            let active_cfg = dev.reg_read(REG_DTX_TX_CFG)?;
            let supercnt_before = dev.reg_read(REG_DTX_SUPERCNT)?;
            thread::sleep(Duration::from_millis(50));
            let supercnt_after = dev.reg_read(REG_DTX_SUPERCNT)?;
            let ploamd_ctrl =
                send_ploamd_locked(dev, pack_ploamd(0xff, 11, &[0; 10]), ploamd_trigger(1)?)?;
            Ok(DtxProbeResult {
                previous_cfg,
                active_cfg,
                supercnt_before,
                supercnt_after,
                ploamd_ctrl,
            })
        })();
        match (result, dev.reg_write(REG_DTX_TX_CFG, previous_cfg)) {
            (result, Ok(())) => result,
            (Ok(_), Err(restore)) => Err(io::Error::new(
                restore.kind(),
                format!("restore dtx_tx_cfg failed: {restore}"),
            )),
            (Err(probe), Err(restore)) => Err(io::Error::new(
                restore.kind(),
                format!("DTX probe failed: {probe}; restore dtx_tx_cfg failed: {restore}"),
            )),
        }
    })
}

/// Encode an OMCI payload into the 64-byte FPP CPU header format sent via
/// `zx279201` with `TPID_OMCI` (`0x0701`).
pub fn encode_omci_eth_frame(payload: &[u8; OMCI_HW_CRC_PDU_LEN]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(OMCI_CPU_HDR_LEN - 4 + payload.len());
    frame.extend_from_slice(&OMCI_CPU_DA);
    frame.extend_from_slice(&OMCI_CPU_SA);
    frame.extend_from_slice(&OMCI_CPU_TYPE);
    frame.resize(OMCI_CPU_HDR_LEN - 4, 0);
    frame.extend_from_slice(payload);
    frame
}

/// Decode an incoming private-TPID `0x0701` OMCI CPU frame returned by `IOC_RX_FRAME`.
pub fn decode_omci_eth_frame(tag: u16, frame: &[u8]) -> Option<&[u8]> {
    if frame.len() <= OMCI_CPU_HDR_LEN
        || frame[12..14] != TPID_OMCI.to_be_bytes()
        || frame[14..16] != tag.to_be_bytes()
    {
        return None;
    }
    Some(&frame[OMCI_CPU_HDR_LEN..])
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn standard_gpon_preserves_unrelated_rxcfg_fields() {
        assert_eq!(standard_gpon_rxcfg(0), 0x010c);
        assert_eq!(standard_gpon_rxcfg(0xa5a5_02ff), 0xa5a5_037c);
    }
}
