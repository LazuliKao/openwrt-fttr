// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! GPON MAC lifecycle (shared save/restore/init/laser), DTX probe, and OMCI CPU-packet codec.

use super::super::profile::{self, ChipRevision, LinkProfile, PonMode};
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

/// Shared GPON MAC register snapshot captured before initialization and restored
/// fail-closed on teardown by both UAPI and ZWRT backends.
#[derive(Clone, Copy, Debug)]
pub struct SavedGponMacCore {
    pub dtx_tx_cfg: u32,
    pub dtx_psync_cfg: u32,
    pub dtx_idle_level: u32,
    pub rsm_eth_cfg_len: u32,
    pub rsmcon_0: u32,
    pub rsm_omci_cfg_len: u32,
    pub mopc_en: u32,
    pub rxcfg: u32,
    pub trdis: u32,
    pub alarmcfg: u32,
    pub ploam_crc_filter: u32,
    pub pon_power_polarity: u32,
    pub nbcdr: u32,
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
    pub giant_frame_en: u32,
    pub dba_ploam_ctrl: u32,
    pub dba_tmctrl: u32,
    pub dba_plo_byte_g: u32,
    pub dba_plo_byte_g2: u32,
    pub dba_sym_gpon_cfg: u32,
    pub dba_cpu_ctrl: u32,
    pub dba_state: DbaMapState,
    pub xgpon_sel: u32,
    pub tcont_fe: u32,
    pub is_8221_family: bool,
}

impl SavedGponMacCore {
    pub(in crate::platform::zte_zx279201) fn capture(
        dev: &impl FppRegIo,
        revision: ChipRevision,
    ) -> io::Result<Self> {
        Ok(Self {
            dtx_tx_cfg: dev.reg_read(REG_DTX_TX_CFG)?,
            dtx_psync_cfg: dev.reg_read(REG_DTX_PSYNC_CFG)?,
            dtx_idle_level: dev.reg_read(REG_DTX_IDLE_LEVEL)?,
            rsm_eth_cfg_len: dev.reg_read(REG_URSM_ETH_CFG_LEN)?,
            rsmcon_0: dev.reg_read(REG_RSMCON_0_G_FPP)?,
            rsm_omci_cfg_len: dev.reg_read(REG_URSM_OMCI_CFG_LEN)?,
            mopc_en: dev.reg_read(REG_MOPC_EN)?,
            rxcfg: dev.reg_read(REG_URX_RXCFG)?,
            trdis: dev.reg_read(REG_URX_TRDIS)?,
            alarmcfg: dev.reg_read(REG_URX_ALARMCFG)?,
            ploam_crc_filter: dev.reg_read(REG_URX_PLOAM_CRC_FILTER)?,
            pon_power_polarity: dev.reg_read(REG_URX_PON_POWER)? & URX_PON_POWER_POL_BIT,
            nbcdr: dev.reg_read(REG_URX_NBCDR)?,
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
            giant_frame_en: dev.reg_read(REG_GIANT_FRAME_EN)?,
            dba_ploam_ctrl: dev.reg_read(REG_DBA_PLOAM_CTRL)?,
            dba_tmctrl: dev.reg_read(REG_DBA_TMCTRL)?,
            dba_plo_byte_g: dev.reg_read(REG_DBA_PLO_BYTE_G)?,
            dba_plo_byte_g2: dev.reg_read(REG_DBA_PLO_BYTE_G2)?,
            dba_sym_gpon_cfg: dev.reg_read(REG_DBA_SYM_GPON_CFG)?,
            dba_cpu_ctrl: dev.reg_read(REG_DBA_CPU_CTRL)?,
            dba_state: dba_map_state(dev)?,
            xgpon_sel: dev.reg_read(REG_GREG_XGPON_SEL)?,
            tcont_fe: urx_ind_read(dev, URX_TCONT_MEM_ID, GPON_ALLOC_ID_SN.into())?,
            is_8221_family: revision.is_8221_family(),
        })
    }

    /// Restore shared GPON MAC registers with DBA halted and DTX forced OFF.
    ///
    /// Callers must park any external optical TX gate (e.g. `REG_OPT_TX_DIS`
    /// or `REG_MINIOLT_TX_DIS`) before invoking this helper.
    pub fn restore_checked(&self, dev: &impl FppRegIo) -> io::Result<()> {
        let mut errors = Vec::new();
        self.restore_into(dev, &mut errors);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }

    pub(in crate::platform::zte_zx279201) fn restore_into(
        &self,
        dev: &impl FppRegIo,
        errors: &mut Vec<String>,
    ) {
        let mut step = |label: &str, res: io::Result<()>| {
            if let Err(err) = res {
                errors.push(format!("{label}: {err}"));
            }
        };
        // Leave CBAE=0 (fail-closed with laser forced OFF) and do not write RO cbardy_g or swovr.
        step("dba_cbae_off", dba_set_cbae(dev, false));
        step("dba_cpu_ctrl_clear", dev.reg_write(REG_DBA_CPU_CTRL, 0));
        step(
            "dba_cycmapa_g",
            dev.reg_write(
                REG_DBA_CYCMAPA_G,
                self.dba_state.cycle_a & DBA_CYCMAP_CYCCON_MASK,
            ),
        );
        step(
            "dba_cycmapb_g",
            dev.reg_write(
                REG_DBA_CYCMAPB_G,
                self.dba_state.cycle_b & DBA_CYCMAP_CYCCON_MASK,
            ),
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
        step(
            "dba_plo_byte_g",
            dev.reg_write(REG_DBA_PLO_BYTE_G, self.dba_plo_byte_g),
        );
        if self.is_8221_family {
            step(
                "dba_plo_byte_g2",
                dev.reg_write(REG_DBA_PLO_BYTE_G2, self.dba_plo_byte_g2),
            );
            step(
                "dba_sym_gpon_cfg",
                dev.reg_write(REG_DBA_SYM_GPON_CFG, self.dba_sym_gpon_cfg),
            );
        }
        step("urx_ponrst", dev.reg_write(REG_URX_PONRST, self.ponrst));
        if self.is_8221_family {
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
        }
        step("urx_win_cfg", dev.reg_write(REG_URX_WIN_CFG, self.win_cfg));
        step("urx_nbcdr", dev.reg_write(REG_URX_NBCDR, self.nbcdr));
        step("rogue_cfg0", dev.reg_write(REG_ROGUE_CFG0, self.rogue_cfg0));
        step("urx_rxcfg", dev.reg_write(REG_URX_RXCFG, self.rxcfg));
        step("urx_trdis", dev.reg_write(REG_URX_TRDIS, self.trdis));
        step(
            "urx_alarmcfg",
            update_reg_bits(dev, REG_URX_ALARMCFG, URX_ALARMCFG_MASK, self.alarmcfg),
        );
        step(
            "urx_crc_filter",
            update_reg_bits(dev, REG_URX_PLOAM_CRC_FILTER, 1, self.ploam_crc_filter),
        );
        step(
            "urx_pon_power",
            update_reg_bits(
                dev,
                REG_URX_PON_POWER,
                URX_PON_POWER_POL_BIT,
                self.pon_power_polarity,
            ),
        );
        if !self.is_8221_family {
            step(
                "urx_hunt_time",
                dev.reg_write(REG_URX_HUNT_TIME, self.hunt_time),
            );
        }
        step(
            "urx_del_cfg0",
            dev.reg_write(REG_URX_DEL_CFG0, self.del_cfg0),
        );
        step(
            "desp_in_fifo_gap",
            dev.reg_write(REG_DESP_IN_FIFO_GAP, self.desp_in_fifo_gap),
        );
        step(
            "dtx_idle_level",
            dev.reg_write(REG_DTX_IDLE_LEVEL, self.dtx_idle_level),
        );
        step(
            "dtx_psync_cfg",
            dev.reg_write(REG_DTX_PSYNC_CFG, self.dtx_psync_cfg),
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
            "rsm_eth_cfg_len",
            dev.reg_write(REG_URSM_ETH_CFG_LEN, self.rsm_eth_cfg_len),
        );
        step(
            "rsm_omci_cfg_len",
            dev.reg_write(REG_URSM_OMCI_CFG_LEN, self.rsm_omci_cfg_len),
        );
        step(
            "dba_cpu_ctrl",
            dev.reg_write(REG_DBA_CPU_CTRL, self.dba_cpu_ctrl),
        );
        step(
            "dtx_tx_cfg",
            dev.reg_write(REG_DTX_TX_CFG, DtxTxCfg::disable_tx(self.dtx_tx_cfg)),
        );
        step("mopc_en", dev.reg_write(REG_MOPC_EN, self.mopc_en));
        step("rsmcon_0", dev.reg_write(REG_RSMCON_0_G_FPP, self.rsmcon_0));
    }
}

/// Saved GPON MAC register state for clean laser-off teardown on the own UAPI backend.
#[derive(Clone, Copy, Debug)]
pub struct SavedGponMacState {
    pub core: SavedGponMacCore,
    pub opt_tx_dis: u32,
}

impl SavedGponMacState {
    pub fn capture(dev: &impl FppRegIo) -> io::Result<Self> {
        let revision = ChipRevision::from_chip_id(dev.reg_read(REG_CHIP_ID)?);
        Self::capture_for_revision(dev, revision)
    }

    pub(in crate::platform::zte_zx279201) fn capture_for_revision(
        dev: &impl FppRegIo,
        revision: ChipRevision,
    ) -> io::Result<Self> {
        Ok(Self {
            core: SavedGponMacCore::capture(dev, revision)?,
            opt_tx_dis: dev.reg_read(REG_OPT_TX_DIS)?,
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
        if let Err(err) = dev.reg_write(REG_OPT_TX_DIS, self.opt_tx_dis | 1) {
            errors.push(format!("opt_tx_dis: {err}"));
        }
        self.core.restore_into(dev, &mut errors);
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
        dev.reg_write(REG_DTX_TX_CFG, DtxTxCfg::enable_tx(dtx))
    } else {
        dev.reg_write(REG_OPT_TX_DIS, tx_dis | 1)?;
        dev.reg_write(REG_DTX_TX_CFG, DtxTxCfg::disable_tx(dtx))
    }
}

fn gpon_rxcfg(current: u32, revision: ChipRevision) -> u32 {
    (current & !URX_RXCFG_GPON_MASK) | revision.gpon_rxcfg_bits()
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
    SavedGponMacState::capture_for_revision(dev, profile.revision)
}

pub(in crate::platform::zte_zx279201) fn configure_gpon_mac(
    dev: &impl FppRegIo,
    saved: &SavedGponMacState,
    profile: &LinkProfile,
) -> io::Result<()> {
    set_laser_enabled(dev, false)?;
    serdes::initialize(dev, profile.serdes)?;
    configure_gpon_mac_core(dev, &saved.core, profile)?;
    set_laser_enabled(dev, false)
}

/// Program shared GPON MAC, URX, DTX, URSM, and DBA registers with TX parked.
pub(in crate::platform::zte_zx279201) fn configure_gpon_mac_core(
    dev: &impl FppRegIo,
    saved: &SavedGponMacCore,
    profile: &LinkProfile,
) -> io::Result<()> {
    dev.reg_write(REG_GIANT_FRAME_EN, 1)?;
    dev.reg_write(REG_DTX_PSYNC_CFG, GPON_PSYNC_VALUE)?;
    dev.reg_write(REG_ROGUE_CFG0, 0)?;
    configure_gpon_receiver(dev, saved, profile)?;
    init_gpon_scheduler(dev, saved, profile)
}

/// Program the shared GPON receiver, packet length bounds, and DTX framing.
pub(in crate::platform::zte_zx279201) fn configure_gpon_receiver(
    dev: &impl FppRegIo,
    saved: &SavedGponMacCore,
    profile: &LinkProfile,
) -> io::Result<()> {
    let rev = profile.revision;
    let is_8221 = rev.is_8221_family();

    dev.reg_write(REG_URX_TRDIS, u32::from(GPON_TEQD_FRAMES))?;
    dev.reg_write(REG_URX_DEL_CFG0, URX_DEL_CFG0_1ERR)?;
    if is_8221 {
        dev.reg_write(REG_URX_DEL_CFG1, URX_DEL_CFG0_1ERR)?;
    }

    update_reg_bits(
        dev,
        REG_URX_ALARMCFG,
        URX_ALARMCFG_MASK,
        URX_ALARMCFG_DEFAULT,
    )?;
    update_reg_bits(dev, REG_URX_PLOAM_CRC_FILTER, 1, 1)?;
    dev.reg_write(REG_URX_RXCFG, gpon_rxcfg(saved.rxcfg, rev))?;
    dev.reg_write(REG_URX_NBCDR, URX_NBCDR_DEFAULT)?;

    if is_8221 {
        dev.reg_write(REG_URX_WIN_CFG, URX_WIN_CFG_8221)?;
        dev.reg_write(REG_URX_PONRST, URX_PONRST_8221)?;
    } else {
        dev.reg_write(REG_URX_WIN_CFG, URX_WIN_CFG_STANDARD_FFFF)?;
        dev.reg_write(REG_URX_PONRST, URX_PONRST_STANDARD_FFFF)?;
    }

    dev.reg_write(REG_URSM_ETH_CFG_LEN, URSM_ETH_CFG_LEN_DEFAULT)?;
    dev.reg_write(REG_URSM_OMCI_CFG_LEN, URSM_OMCI_CFG_LEN_DEFAULT)?;
    dev.reg_write(REG_DTX_IDLE_LEVEL, DTX_IDLE_LEVEL_DEFAULT)?;
    let dtx = dev.reg_read(REG_DTX_TX_CFG)?;
    dev.reg_write(REG_DTX_TX_CFG, DtxTxCfg::apply_gpon_link_cfg(dtx, false))?;

    update_reg_bits(
        dev,
        REG_URX_PON_POWER,
        URX_PON_POWER_POL_BIT,
        URX_PON_POWER_POL_BIT,
    )?;
    dev.reg_write(
        REG_DESP_IN_FIFO_GAP,
        (saved.desp_in_fifo_gap & !0xff) | DESP_IN_AFULL_GAP_DEFAULT,
    )?;

    if !is_8221 {
        dev.reg_write(REG_URX_HUNT_TIME, URX_HUNT_TIME_FFFF)?;
        dev.reg_write(
            REG_GREG_XGPON_SEL,
            saved.xgpon_sel | GREG_XGPON_SEL_BIT_ORDER_EN,
        )?;
    } else {
        dev.reg_write(
            REG_GREG_XGPON_SEL,
            GREG_XGPON_SEL_8221_INIT | GREG_XGPON_SEL_BIT_ORDER_EN,
        )?;
        dev.reg_write(REG_URX_OPT_RSTCFG, URX_OPT_RSTCFG_8221)?;
        dev.reg_write(REG_URX_BCDR_RSTCFG, URX_BCDR_RSTCFG_8221)?;
        dev.reg_write(REG_URX_BCDR_SETCFG, URX_BCDR_SETCFG_8221)?;
        dev.reg_write(
            REG_URX_PON_201,
            (saved.urx_pon_201 & !URX_PON_201_SN_DUAL_ALLOCID_MASK)
                | URX_PON_201_SYM_MODE_SEL
                | URX_PON_201_SN_DUAL_ALLOCID_VAL,
        )?;
    }
    Ok(())
}

pub(in crate::platform::zte_zx279201) fn init_gpon_scheduler(
    dev: &impl FppRegIo,
    _saved: &SavedGponMacCore,
    profile: &LinkProfile,
) -> io::Result<()> {
    dba_init_idle_maps(dev)?;
    dev.reg_write(REG_DBA_PLO_BYTE_G, DBA_PLO_BYTE_G_DEFAULT)?;
    if profile.revision.is_8221_family() {
        dev.reg_write(REG_DBA_PLO_BYTE_G2, DBA_PLO_BYTE_G2_8221)?;
        dev.reg_write(REG_DBA_SYM_GPON_CFG, 0)?;
    }
    dev.reg_write(REG_DBA_PLOAM_CTRL, DBA_PLOAM_CTRL_STATIC_BWMAP)?;
    dev.reg_write(REG_DBA_TMCTRL, DBA_TMCTRL_STATIC_BWMAP)?;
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

    /// Apply GPON DTX framing bits while preserving TX gate bits.
    pub const fn apply_gpon_link_cfg(raw: u32, tx_fec_en: bool) -> u32 {
        let base = (raw | Self::BIT_ORDER | Self::BIT_AESEN | Self::BIT_SCREN) & !Self::BIT_FECEN;
        if tx_fec_en {
            base | Self::BIT_FECEN
        } else {
            base
        }
    }

    /// Enable GPON DTX (ORDER | AESEN | SCREN | TXEN, FEC=0, PONDIS_SOFT=0).
    pub const fn enable_tx(raw: u32) -> u32 {
        (Self::apply_gpon_link_cfg(raw, false) | Self::BIT_TXEN) & !Self::BIT_PONDIS_SOFT
    }

    /// Disable GPON DTX fail-closed (TXEN=0, PONDIS_SOFT=1).
    pub const fn disable_tx(raw: u32) -> u32 {
        (raw & !Self::BIT_TXEN) | Self::BIT_PONDIS_SOFT
    }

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
    use std::{cell::RefCell, collections::BTreeMap};

    struct MockMacRegs {
        regs: RefCell<BTreeMap<u32, u32>>,
        writes: RefCell<Vec<(u32, u32)>>,
    }

    impl MockMacRegs {
        fn new(initial: &[(u32, u32)]) -> Self {
            let mut regs = BTreeMap::new();
            regs.insert(REG_DBA_CBAC, DBA_CBAC_CBARDY_G);
            regs.insert(REG_DBA_BWMST, 1);
            regs.insert(REG_URX_IND_STA, 1);
            for &(addr, val) in initial {
                regs.insert(addr, val);
            }
            Self {
                regs: RefCell::new(regs),
                writes: RefCell::new(Vec::new()),
            }
        }

        fn get(&self, addr: u32) -> u32 {
            self.regs.borrow().get(&addr).copied().unwrap_or(0)
        }
    }

    impl FppRegIo for MockMacRegs {
        fn reg_read(&self, addr: u32) -> io::Result<u32> {
            Ok(self.get(addr))
        }

        fn reg_write(&self, addr: u32, value: u32) -> io::Result<()> {
            self.writes.borrow_mut().push((addr, value));
            let stored = if addr == REG_DBA_CBAC {
                (value & DBA_CBAC_RW_MASK) | DBA_CBAC_CBARDY_G
            } else {
                value
            };
            self.regs.borrow_mut().insert(addr, stored);
            Ok(())
        }

        fn with_register_transaction<T>(
            &self,
            run: impl FnOnce() -> io::Result<T>,
        ) -> io::Result<T> {
            run()
        }
    }

    #[test]
    fn gpon_rxcfg_preserves_unrelated_fields_and_distinguishes_rev0() {
        assert_eq!(gpon_rxcfg(0, ChipRevision::StandardFfff), 0x010c);
        assert_eq!(gpon_rxcfg(0, ChipRevision::Rev8221), 0x010c);
        assert_eq!(gpon_rxcfg(0, ChipRevision::Rev0), 0x0008);
        assert_eq!(
            gpon_rxcfg(0xa5a5_02ff, ChipRevision::StandardFfff),
            0xa5a5_037c
        );
        assert_eq!(gpon_rxcfg(0xa5a5_02ff, ChipRevision::Rev0), 0xa5a5_0278);
    }

    #[test]
    fn dtx_tx_cfg_helpers_match_gpon_link_cfg_and_laser_gates() {
        assert_eq!(DtxTxCfg::apply_gpon_link_cfg(0x05, false), 0x35);
        assert_eq!(DtxTxCfg::apply_gpon_link_cfg(0x0d, false), 0x35);
        assert_eq!(DtxTxCfg::apply_gpon_link_cfg(0x05, true), 0x3d);
        assert_eq!(DtxTxCfg::enable_tx(0x05), 0x36);
        assert_eq!(DtxTxCfg::enable_tx(0x0d), 0x36);
        assert_eq!(DtxTxCfg::disable_tx(0x36), 0x35);
    }

    #[test]
    fn standard_ffff_init_programs_gpon_regs_and_restores_cleanly() {
        let initial = [
            (REG_DTX_TX_CFG, 0x05),
            (REG_DTX_IDLE_LEVEL, 0x01a0_0080),
            (REG_URSM_ETH_CFG_LEN, 0x0040_3fff),
            (REG_URSM_OMCI_CFG_LEN, 0x0030_07bc),
            (REG_URX_NBCDR, 0x0001_0404),
            (REG_URX_ALARMCFG, 0x1234_0000),
            (REG_URX_PON_POWER, 0x0000_0055),
            (REG_DESP_IN_FIFO_GAP, 0x0001_0020),
            (REG_GREG_XGPON_SEL, 0x0000_0654),
            (REG_DBA_PLO_BYTE_G, 0x2100_2100),
        ];
        let dev = MockMacRegs::new(&initial);
        let profile = profile::resolve(Board::G7615Av5, 0xffff_ffff, PonMode::Gpon).unwrap();
        let saved = SavedGponMacCore::capture(&dev, profile.revision).unwrap();
        configure_gpon_mac_core(&dev, &saved, profile).unwrap();

        assert_eq!(dev.get(REG_URX_NBCDR), URX_NBCDR_DEFAULT);
        assert_eq!(dev.get(REG_URX_WIN_CFG), URX_WIN_CFG_STANDARD_FFFF);
        assert_eq!(dev.get(REG_URX_PONRST), URX_PONRST_STANDARD_FFFF);
        assert_eq!(dev.get(REG_URX_RXCFG), URX_RXCFG_GPON_NONZERO);
        assert_eq!(dev.get(REG_URX_ALARMCFG), 0x1234_0344);
        assert_eq!(dev.get(REG_URX_PLOAM_CRC_FILTER), 1);
        assert_eq!(dev.get(REG_URX_PON_POWER), 0x4000_0055);
        assert_eq!(dev.get(REG_URSM_ETH_CFG_LEN), URSM_ETH_CFG_LEN_DEFAULT);
        assert_eq!(dev.get(REG_URSM_OMCI_CFG_LEN), URSM_OMCI_CFG_LEN_DEFAULT);
        assert_eq!(dev.get(REG_DTX_IDLE_LEVEL), DTX_IDLE_LEVEL_DEFAULT);
        assert_eq!(dev.get(REG_DTX_TX_CFG), 0x35);
        assert_eq!(dev.get(REG_DESP_IN_FIFO_GAP), 0x0001_0015);
        assert_eq!(dev.get(REG_URX_HUNT_TIME), URX_HUNT_TIME_FFFF);
        assert_eq!(dev.get(REG_GREG_XGPON_SEL), 0x0000_0754);
        assert_eq!(dev.get(REG_DBA_PLO_BYTE_G), DBA_PLO_BYTE_G_DEFAULT);
        assert_eq!(dev.get(REG_DBA_PLOAM_CTRL), DBA_PLOAM_CTRL_STATIC_BWMAP);
        assert!(!dev
            .writes
            .borrow()
            .iter()
            .any(|&(addr, _)| addr == REG_OPT_CTRL_CFG));
        let pos = |reg| {
            dev.writes
                .borrow()
                .iter()
                .position(|&(addr, _)| addr == reg)
                .unwrap()
        };
        assert!(pos(REG_URX_RXCFG) < pos(REG_URX_NBCDR));
        assert!(pos(REG_URX_NBCDR) < pos(REG_URX_WIN_CFG));

        saved.restore_checked(&dev).unwrap();
        for &(addr, val) in &initial {
            assert_eq!(dev.get(addr), val, "reg {addr:#08x} was not restored");
        }
    }

    #[test]
    fn rev0_and_rev8221_program_8221_extras_and_distinct_rxcfg() {
        for (chip_id, expected_rxcfg) in [
            (0x0000_0001u32, URX_RXCFG_GPON_REV0),
            (0x201d_0001u32, URX_RXCFG_GPON_NONZERO),
        ] {
            let dev = MockMacRegs::new(&[(REG_DTX_TX_CFG, 0x05)]);
            let profile = profile::resolve(Board::Generic, chip_id, PonMode::Gpon).unwrap();
            let saved = SavedGponMacCore::capture(&dev, profile.revision).unwrap();
            configure_gpon_mac_core(&dev, &saved, profile).unwrap();

            assert_eq!(dev.get(REG_URX_RXCFG), expected_rxcfg);
            assert_eq!(dev.get(REG_GREG_XGPON_SEL), GREG_XGPON_SEL_8221_INIT);
            assert_eq!(dev.get(REG_URX_NBCDR), URX_NBCDR_DEFAULT);
            assert_eq!(dev.get(REG_URX_WIN_CFG), URX_WIN_CFG_8221);
            assert_eq!(dev.get(REG_URX_PONRST), URX_PONRST_8221);
            assert_eq!(dev.get(REG_URX_DEL_CFG1), URX_DEL_CFG0_1ERR);
            assert_eq!(dev.get(REG_URX_OPT_RSTCFG), URX_OPT_RSTCFG_8221);
            assert_eq!(dev.get(REG_URX_BCDR_RSTCFG), URX_BCDR_RSTCFG_8221);
            assert_eq!(dev.get(REG_URX_BCDR_SETCFG), URX_BCDR_SETCFG_8221);
            assert_eq!(dev.get(REG_DBA_PLO_BYTE_G), DBA_PLO_BYTE_G_DEFAULT);
            assert_eq!(dev.get(REG_DBA_PLO_BYTE_G2), DBA_PLO_BYTE_G2_8221);
            assert_eq!(dev.get(REG_DBA_SYM_GPON_CFG), 0);
        }
    }
}
