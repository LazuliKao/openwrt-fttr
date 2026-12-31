// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ZX279201 FPP GPON register addresses, bitfields, protocol constants, and
//! SerDes register profiles.

use std::time::Duration;

pub const REG_TOP_STATUS: u32 = 0x0000_0000;
pub const REG_INIT_STATUS: u32 = 0x0000_0005;
pub const REG_SERDES_RST_STATUS: u32 = 0x0000_0009;
pub const REG_OPTICAL_STATUS: u32 = 0x0000_000a;
pub const REG_GPIO_OUT: u32 = 0x0000_0038;
pub const REG_CHIP_ID: u32 = 0x0000_004c;
/// `opt_txdis` register alias observed on ZX279201 (`0x004400`, mirrors `0x000000`).
pub const REG_OPT_TX_DIS: u32 = 0x0000_4400;

pub const REG_GPON_RST_HW: u32 = 0x0003_0030;
pub const REG_GPON_RST_SOFT: u32 = 0x0003_0031;
pub const REG_GPON_INIT_DONE: u32 = 0x0003_0035;
pub const REG_GREG_XGPON_SEL: u32 = 0x0003_004a;
pub const REG_ROGUE_CFG0: u32 = 0x0003_0055;
pub const REG_GIANT_FRAME_EN: u32 = 0x0003_0064;
pub const REG_OPT_CTRL_CFG: u32 = 0x0003_0065;

pub const REG_URX_IND_CMD: u32 = 0x0003_0205;
pub const REG_URX_IND_STA: u32 = 0x0003_0206;
pub const REG_URX_IND_DATA0: u32 = 0x0003_0207;
pub const REG_URX_IND_DATA1: u32 = 0x0003_0208;
pub const REG_URX_IND_DATA2: u32 = 0x0003_0209;
pub const REG_URX_IND_DATA3: u32 = 0x0003_020a;
pub const REG_URX_IND_DATA4: u32 = 0x0003_020b;
/// `delcfg1` (8221/0 revision only).
pub const REG_URX_DEL_CFG1: u32 = 0x0003_020c;
/// `urxr2urc_hunt_time` (`0xFFFF` revision only).
/// `[14:9]=setidle_use_en`, `[8]=sn_delwin_en`, `[7:0]=urxr2udlim_eop_pre_time`.
pub const REG_URX_HUNT_TIME: u32 = 0x0003_021b;
pub const REG_URX_TRDIS: u32 = 0x0003_0220;
pub const REG_URX_RXCFG: u32 = 0x0003_0221;
pub const REG_URX_ALARMCFG: u32 = 0x0003_0222;
pub const REG_URX_DEL_CFG0: u32 = 0x0003_0223;
pub const REG_URX_WIN_CFG: u32 = 0x0003_0224;
pub const REG_URX_PONRST: u32 = 0x0003_0225;
/// GPON upstream PLOAMu FIFO data and status registers.
pub const REG_UPPPFDT0: u32 = 0x0003_0226;
pub const REG_UPPPFDT1: u32 = 0x0003_0227;
pub const REG_UPPPFDT2: u32 = 0x0003_0228;
pub const REG_UPPPFDT3: u32 = 0x0003_0229;
pub const REG_UPPPFDT4: u32 = 0x0003_022a;
pub const REG_UPPPFDT5: u32 = 0x0003_022b;
pub const REG_UPPPFDTS: u32 = 0x0003_022c;
pub const REG_URX_PON_POWER: u32 = 0x0003_022d;
pub const REG_URX_PLOAM_CRC_FILTER: u32 = 0x0003_022f;
pub const REG_PLM_CRC_ERR_CNT: u32 = 0x0003_0233;
pub const REG_PLM_CRC_OK_CNT: u32 = 0x0003_0234;
pub const REG_NO_MESSAGE_CNT: u32 = 0x0003_0235;
pub const REG_URX_INIT_DONE: u32 = 0x0003_0236;
pub const REG_URX_RXSTS: u32 = 0x0003_0240;
pub const REG_URX_PON_201: u32 = 0x0003_0251;
pub const REG_URX_OPT_RSTCFG: u32 = 0x0003_0290;
pub const REG_URX_BCDR_RSTCFG: u32 = 0x0003_0291;
pub const REG_URX_BCDR_SETCFG: u32 = 0x0003_0292;
pub const REG_UGTC_BSTSEOP_CNT: u32 = 0x0003_02a0;
pub const REG_UGTC_ALLOC_CNT: u32 = 0x0003_02a1;
pub const REG_UGTC_PLOAM_CNT: u32 = 0x0003_02a2;

pub const REG_DTX_TX_CFG: u32 = 0x0003_0400;
pub const REG_DTX_SUPERCNT: u32 = 0x0003_0401;
pub const REG_DTX_PSYNC_CFG: u32 = 0x0003_0410;
pub const GPON_PSYNC_VALUE: u32 = 0xb6ab_31e0;
pub const REG_DGTC_BWM_CNT: u32 = 0x0003_0486;
/// `desp_in_fifo_gap` (`[7:0]=afull_gap`).
pub const REG_DESP_IN_FIFO_GAP: u32 = 0x0003_04ec;

pub const REG_PLOAMD_CTRL: u32 = 0x0003_04a0;
pub const REG_PLOAMD_DATA0: u32 = 0x0003_04a1;
pub const REG_PLOAMD_DATA1: u32 = 0x0003_04a2;
pub const REG_PLOAMD_DATA2: u32 = 0x0003_04a3;
pub(super) const PLOAMD_BUSY: u32 = 1;
pub(super) const PLOAMD_TIMEOUT: Duration = Duration::from_millis(20);

pub const REG_DBA_BWMCMD: u32 = 0x0003_0a05;
pub const REG_DBA_BWMST: u32 = 0x0003_0a06;
pub const REG_DBA_BWMDAT0: u32 = 0x0003_0a07;
pub const REG_DBA_BWMDAT1: u32 = 0x0003_0a08;
pub const REG_DBA_BWMDAT2: u32 = 0x0003_0a09;
pub const REG_DBA_BWMDAT3: u32 = 0x0003_0a0a;
pub const REG_DBA_BWMDAT4: u32 = 0x0003_0a0b;
pub const REG_DBA_BWMDAT5: u32 = 0x0003_0a0c;
pub const REG_DBA_BWMDAT6: u32 = 0x0003_0a0d;
pub const REG_DBA_CYCMAPA_G: u32 = 0x0003_0a40;
pub const REG_DBA_CYCMAPB_G: u32 = 0x0003_0a42;
pub const REG_DBA_CBAC: u32 = 0x0003_0a44;
pub const REG_DBA_TMCTRL: u32 = 0x0003_0a45;
pub const REG_DBA_CBAS: u32 = 0x0003_0a80;
pub const REG_DBA_CPU_CTRL: u32 = 0x0003_0aca;
pub const REG_DBA_PLOAM_CTRL: u32 = 0x0003_0ad2;
/// `dba_plo_byte1_g` (word `0x030ad4`).
pub const REG_DBA_PLO_BYTE_G: u32 = 0x0003_0ad4;
/// `dba_plo_byte1_g2` (word `0x030adc`).
pub const REG_DBA_PLO_BYTE_G2: u32 = 0x0003_0adc;
pub const REG_DBA_CHS: u32 = 0x0003_0b00;

/// `dba_cbac` (`0x030a44`) bits.
/// `cbardy_g` and `cbardy_xg` are hardware read-only (RO); only `cbae` and `swovr` are RW.
pub const DBA_CBAC_CBAE: u32 = 1 << 0;
pub const DBA_CBAC_SWOVR: u32 = 1 << 8;
pub const DBA_CBAC_RW_MASK: u32 = DBA_CBAC_CBAE | DBA_CBAC_SWOVR;
pub const DBA_CBAC_CBARDY_XG: u32 = 1 << 15;
pub const DBA_CBAC_CBARDY_G: u32 = 1 << 16;

/// `dba_cycmap{a,b}_g` (`0x030a40` / `0x030a42`) fields.
pub const DBA_CYCMAP_CYCCON_MASK: u32 = 0x0fff;
pub const DBA_CYCMAP_CYCCTR_SHIFT: u32 = 16;

/// `dba_cbas` (`0x030a80`) fields.
pub const DBA_CBAS_ACTMAP: u32 = 1 << 16;
pub const DBA_CBAS_RDPTR_G_MASK: u32 = 0x1fff;

/// `dba_cpu_ctrl` (`0x030aca`) bits.
pub const DBA_CPU_CTRL_FORCE_BWM: u32 = 1 << 0;
pub const DBA_CPU_CTRL_REQ_BWM: u32 = 1 << 1;
pub const DBA_CPU_CTRL_TBL_REQ: u32 = 1 << 2;
pub const DBA_CPU_CTRL_SN_START: u32 = 1 << 4;

/// `dba_chs` (`0x030b00`) bits.
pub const DBA_CHS_CH_SEL: u32 = 1 << 0;
pub const DBA_CHS_TBL_ACK: u32 = 1 << 1;
pub const DBA_CHS_SN_END: u32 = 1 << 2;

/// `urx_tcont_entry` indirect memory ID.
pub const URX_TCONT_MEM_ID: u8 = 3;

/// GPON `urx_onu_alarm`, one word per ONU-ID, read via URX indirect memory.
pub(super) const URX_ONU_ALARM_MEM_ID: u8 = 4;
pub(super) const URX_ONU_ALARM_ENTRIES: u8 = 128;

/// TDMDBA/TDBA GPON double-buffered BWmap indirect memory IDs.
pub const DBA_MAPA_GPON_MEM_ID: u8 = 0;
pub const DBA_MAPB_GPON_MEM_ID: u8 = 1;

/// `ursm_ind_*` / `rsmcon_0` indirect access registers.
pub const REG_URSM_IND_CMD_G_FPP: u32 = 0x0004_1005;
pub const REG_URSM_IND_STA_G_FPP: u32 = 0x0004_1006;
pub const REG_URSM_IND_DATA0_G_FPP: u32 = 0x0004_1007;
pub const REG_RSMCON_0_G_FPP: u32 = 0x0004_1009;

/// `rsm_des_0` (`< 0x800`) and `rsm_des_1` (`>= 0x800`) bases in `ursm_ind_cmd`.
pub const URSM_RSM_DES_0_MEM_ID: u16 = 0;
pub const URSM_RSM_DES_0_BASE: u32 = 0x0010_0000;
pub const URSM_RSM_DES_1_BASE: u32 = 0x0110_0000;

/// Legacy aliases kept only for probe register-map cross-checks.
pub const REG_URSM_IND_CMD: u32 = 0x0004_0005;
pub const REG_URSM_IND_STA: u32 = 0x0004_0006;
pub const REG_URSM_IND_DATA0: u32 = 0x0004_0007;
pub const REG_RSMCON_0: u32 = 0x0004_0009;
pub const RSMCON_OMCI_HW_CRC: u32 = (1 << 4) | 1;
pub const RSMCON_CRC_DISABLE: u32 = 1 << 1;
pub const REG_MOPC_EN: u32 = 0x0004_0313;

// Reset values observed on reference hardware:
// `00:d0:d0:ff:ff:ff`, `00:d0:d0:ff:ff:fe`, `0x0701`, `0x0702`, `0x07030000`, `0x07040000`.
pub const REG_OMCI_CFG_DAH: u32 = 0x0005_0414;
pub const REG_OMCI_CFG_DAL: u32 = 0x0005_0415;
pub const REG_OMCI_CFG_SAH: u32 = 0x0005_0416;
pub const REG_OMCI_CFG_SAL: u32 = 0x0005_0417;
pub const REG_OMCI_CFG_TPID: u32 = 0x0005_0419;
pub const REG_ETH_CFG_TPID: u32 = 0x0005_041a;
pub const REG_2P5_CFG_TPID: u32 = 0x0005_041b;
pub const REG_LB_CFG_TPID: u32 = 0x0005_041c;

pub const OMCI_CFG_DAH_VAL: u32 = 0x00d0_d0ff;
pub const OMCI_CFG_DAL_VAL: u32 = 0x0000_ffff;
pub const OMCI_CFG_SAH_VAL: u32 = 0x00d0_d0ff;
pub const OMCI_CFG_SAL_VAL: u32 = 0x0000_fffe;
pub const OMCI_CFG_TPID_VAL: u32 = 0x0000_0701;
pub const ETH_CFG_TPID_VAL: u32 = 0x0000_0702;

pub const REG_PON_SERDES_RATE: u32 = 0x0006_004c;
pub const REG_PON_SERDES_CTRL: u32 = 0x0006_0054;
pub const REG_PON_SERDES_PLL: u32 = 0x0006_00d0;
pub const REG_PON_SERDES_RX: u32 = 0x0006_00e4;
pub const REG_INNER_LINK: u32 = 0x000b_0021;

/// GPON frame & Alloc-ID constants.
pub const GPON_FRAME_BYTES: u16 = 19440;
pub const GPON_FRAME_BITS: i64 = 19440 * 8;
pub const GPON_TEQD_FRAMES: u8 = 2;
pub const GPON_ALLOC_ID_SN: u16 = 254;
pub const GPON_ALLOC_ID_DATA_BASE: u16 = 0x0100;
pub const GPON_ALLOC_ID_IDLE: u16 = 4095;
pub const GPON_BURST_GAP: u16 = 0x90;
pub const GPON_OMCI_GRANT_LEN: u16 = 256;
pub const GPON_SN_WIN_START: u16 = 14201;
pub const GPON_SN_WIN_STOP: u16 = 14201 + 12;
pub const GPON_RANGING_GUARD_STOP: u16 = 19400;

/// URSM destination codes (`rsm_des_0`, `mem_id = 1` via `REG_URSM_IND_CMD_G_FPP`).
pub const URSM_DEST_DROP: u8 = 0;
pub const URSM_DEST_ETH_0702: u8 = 1;
pub const URSM_DEST_OMCI_0701: u8 = 2;

/// Native 1.244G overrides for the `0x201d / 8221` revision,
/// verified during live GPON ONU discovery.
pub const GPON_SERDES_8221_NATIVE_OVERRIDES: &[(u32, u32)] = &[
    (0x060048, 0x071c_eb2a),
    (0x06004c, 0x6200_2200),
    (0x0600c0, 0x0091_e048),
];

/// GPON `Upstream_Overhead` (`0x01`) and `Extended_Burst_Length` (`0x14`) defaults.
/// `T3_RANGED = 0x20` (32 bytes, tuned for the AV5 `0xFFFF` profile; the
/// standard GPON default is `0x11`) replaces the 11-byte short preamble which
/// caused ~1,800–1,960 BIP/s (`0x030270`).
pub const GPON_UPSTREAM_OVERHEAD_PAYLOAD: [u8; 10] =
    [0x20, 0x00, 0x00, 0xaa, 0xab, 0x59, 0x83, 0x20, 0x00, 0x00];
pub const GPON_EXT_BURST_PRE_RANGING: u8 = 119;
pub const GPON_EXT_BURST_POST_RANGING: u8 = 0x20;

/// GPON URX parameters for the `0x201d / 8221` profile.
/// `rxcfg` sets `dyinggasp_hardware[8]=1`, `rx_bit_order_cfg[7]=1`,
/// `hecrtl_filt_cfg[6:5]=3`, `desen[3]=1`, `hechen[2]=1`, `pon_width[1]=1`.
pub const URX_RXCFG_DEFAULT: u32 = 0x0000_01ee;
/// Paired setting for the `0xFFFF` revision:
/// `dyinggasp_hardware[8]=1`, `rx_bit_order_cfg[7]=0`, `hecrtl_filt_cfg[6:5]=3`,
/// `desen[3]=1`, `hechen[2]=1`, `pon_width[1]=0`. (Reset `hecrtl_filt_cfg[6:5]=0`
/// yields `0x010c`.) MUST be paired with `REG_GREG_XGPON_SEL`
/// `GREG_XGPON_SEL_BIT_ORDER_EN` (`1 << 8 = 1`).
pub const URX_RXCFG_FFFF: u32 = 0x0000_016c;
pub const URX_DEL_CFG0_1ERR: u32 = 0x2fab_5983;
pub const URX_WIN_CFG_8221: u32 = 0x301d_211d;
/// Standard `0xFFFF` RX window configuration is `0x0004_1f1b`
/// (`delwin_sym=0x00`, `onethr_waitwin_sym=0x04`, `delwin=0x1f`, `waitwin=0x1b`).
///
/// The value below (`0x001d_211b`) combines `onethr=29 / delwin=33` with
/// `delwin_sym=0 / waitwin=27` for the legacy AV5 profile.
pub const URX_WIN_CFG_FFFF: u32 = 0x001d_211b;
/// `bcdr_pol=1, bcdr_wid=4, r_rst_opt_start=1, r_rst_opt_sd=1,`
/// `bcdr_pretm=0x2e (46), opt_pol=1, opt_wid=3, ed_sel=0, opt_sd_pol=1, opt_pretm=0x39 (57)`.
pub const URX_PONRST_8221: u32 = 0xa62e_9939;
/// `0xFFFF` revision PON reset configuration (default is `0xa62c_9937`).
/// Paired with `URX_RXCFG_FFFF`, `GREG_XGPON_SEL_BIT_ORDER_EN`, and `T3_RANGED=0x20`,
/// `0xa630_9937` (`bcdr_pretm=0x30, opt_pretm=0x37`) passed 10 s zero-error checks;
/// re-measure if `URX_WIN_CFG_FFFF` is switched to `0x0004_1f1b`.
pub const URX_PONRST_FFFF: u32 = 0xa630_9937;
/// Hunt time configuration for the `0xFFFF` revision (`63, 1, 0x80`).
pub const URX_HUNT_TIME_FFFF: u32 = (63 << 9) | (1 << 8) | 0x80;
/// `urx2urc_snrg_len=13 (0x0d), urx_opt_pretm=57 (0x39)`.
pub const URX_OPT_RSTCFG_8221: u32 = 0x000d_0039;
/// `pol=1, wid=4, pretm=46 (0x2e)`.
pub const URX_BCDR_RSTCFG_8221: u32 = 0x0000_142e;
/// `pol=1, wid=4, pretm=48 (0x30)`.
pub const URX_BCDR_SETCFG_8221: u32 = 0x0000_1430;
/// `urx2urc_sym_mode_sel[18]=1`, `sn_dual_allocid[13:0]=0x7ff`.
pub const URX_PON_201_SYM_MODE_SEL: u32 = 1 << 18;
pub const URX_PON_201_SN_DUAL_ALLOCID_MASK: u32 = 0x3fff;
pub const URX_PON_201_SN_DUAL_ALLOCID_VAL: u32 = 0x07ff;
/// `xgpon_sel.bit_order_en[8]=1`.
pub const GREG_XGPON_SEL_BIT_ORDER_EN: u32 = 1 << 8;
/// Default DTX descriptor-in FIFO almost-full gap.
pub const DESP_IN_AFULL_GAP_DEFAULT: u32 = 21;

/// ITU-T G.984.3 downstream PLOAM message IDs.
pub const PLOAM_MSG_UPSTREAM_OVERHEAD: u8 = 0x01;
pub const PLOAM_MSG_ASSIGN_ONU_ID: u8 = 0x03;
pub const PLOAM_MSG_RANGING_TIME: u8 = 0x04;
pub const PLOAM_MSG_DEACTIVATE_ONU_ID: u8 = 0x05;
pub const PLOAM_MSG_ASSIGN_ALLOC_ID: u8 = 0x0a;
pub const PLOAM_MSG_SN_MASK: u8 = 0x0c;
pub const PLOAM_MSG_CONFIGURE_PORT_ID: u8 = 0x0e;
pub const PLOAM_MSG_EXT_BURST_LEN: u8 = 0x14;

/// ITU-T G.984.3 upstream PLOAM message IDs.
pub const PLOAMU_MSG_SN_ONU: u8 = 0x01;
pub const PLOAMU_MSG_PASSWORD: u8 = 0x02;
pub const PLOAMU_MSG_ACK: u8 = 0x09;

/// OMCI CPU packet envelope constants (`TPID_OMCI = 0x0701`).
pub const OMCI_CPU_DA: [u8; 6] = [0x00, 0xd0, 0xd0, 0xff, 0xff, 0xff];
pub const OMCI_CPU_SA: [u8; 6] = [0x00, 0xd0, 0xd0, 0xff, 0xff, 0xfe];
pub const OMCI_CPU_HDR_LEN: usize = 64;
pub const OMCI_CPU_TYPE: [u8; 2] = [0x08, 0x00];
pub const OMCI_HW_CRC_PDU_LEN: usize = 44;

/// ZX279201 GPON SerDes register sequence for the `0x201d / 8221` revision.
pub const GPON_SERDES_8221_PROFILE: &[(u32, u32)] = &[
    (REG_PON_SERDES_CTRL, 0x0020_0100),
    (0x060000, 0xe000_0004),
    (0x060004, 0x50a8_40a1),
    (0x060008, 0x013e_860f),
    (0x06000c, 0x06c0_c253),
    (0x060010, 0x4000_0048),
    (0x060014, 0x1f00_6103),
    (0x060018, 0x007f_8000),
    (0x06001c, 0x0023_0420),
    (0x060020, 0x8000_0100),
    (0x060024, 0x0003_0000),
    (0x060028, 0x0c63_3830),
    (0x06002c, 0x0000_0007),
    (0x060030, 0x0000_0020),
    (0x060034, 0x9199_e000),
    (0x060038, 0x2150_0804),
    (0x06003c, 0x0004_4c63),
    (0x060040, 0x05ab_d118),
    (0x060044, 0x0000_0200),
    (0x060048, 0x0f1c_eb2a),
    (0x06004c, 0x6000_2200),
    (0x060050, 0x3410_0003),
    (0x060058, 0x0000_0080),
    (0x06005c, 0x0000_0000),
    (0x060060, 0x2005_54a8),
    (0x060064, 0x63f4_8091),
    (0x060068, 0x0100_0000),
    (0x06006c, 0x10cb_3b00),
    (0x060070, 0xa900_4000),
    (0x060074, 0x1067_0002),
    (0x060078, 0x0000_00da),
    (0x06007c, 0xf200_00c8),
    (0x060080, 0x103f_103f),
    (0x060084, 0x0100_0200),
    (0x060088, 0x0002_0001),
    (0x06008c, 0x1000_0000),
    (0x060090, 0x0000_201c),
    (0x060094, 0x8000_0100),
    (0x060098, 0x0000_00ff),
    (0x06009c, 0x5555_5500),
    (0x0600a0, 0x5555_5555),
    (0x0600a4, 0x0055_5555),
    (0x0600a8, 0x3200_0818),
    (0x0600ac, 0x4000_2000),
    (0x0600b0, 0x0000_000c),
    (0x0600b4, 0x0100_0000),
    (0x0600b8, 0x0000_0080),
    (0x0600bc, 0x4001_0000),
    (0x0600c0, 0x0091_e040),
    (0x060114, 0x080d_c000),
    (0x060118, 0xe000_0420),
    (0x06011c, 0x047b_c000),
    (0x060120, 0x0000_02a2),
    (0x060124, 0x8008_0409),
    (0x060128, 0x2014_1004),
    (0x06012c, 0x240f_0217),
    (0x060130, 0x0000_0128),
];

/// ZX279201 native 1.244G SerDes sequence for the `0xFFFF` revision.
pub const GPON_SERDES_FFFF_PROFILE: &[(u32, u32)] = &[
    (REG_PON_SERDES_CTRL, 0x0000_0100),
    (0x060000, 0xe000_0004),
    (0x060004, 0x50a8_40a1),
    (0x060008, 0x013e_860f),
    (0x06000c, 0x06c0_c253),
    (0x060010, 0x0000_0048),
    (0x060014, 0x1f00_6103),
    (0x060018, 0x007f_8000),
    (0x06001c, 0x0023_0420),
    (0x060020, 0x8000_0100),
    (0x060024, 0x0003_0000),
    (0x060028, 0x0c63_3830),
    (0x06002c, 0x0000_0007),
    (0x060030, 0x0000_0020),
    (0x060034, 0x0d99_e000),
    (0x060038, 0x0000_0008),
    (0x06003c, 0x00ff_0000),
    (0x060040, 0x05a8_d100),
    (0x060044, 0x0000_0200),
    (0x060048, 0x0704_eb2a),
    (0x06004c, 0x6200_2200),
    (0x060050, 0x3400_0003),
    (0x060058, 0x0000_0080),
    (0x06005c, 0x0000_0000),
    (0x060060, 0x2005_54a8),
    (0x060064, 0x63f4_8091),
    (0x060068, 0x0100_0000),
    (0x06006c, 0x10cb_3b00),
    (0x060070, 0xa900_4000),
    (0x060074, 0x1067_0002),
    (0x060078, 0x0000_00da),
    (0x06007c, 0xf200_00c8),
    (0x060080, 0x103f_103f),
    (0x060084, 0x0100_0200),
    (0x060088, 0x0002_0001),
    (0x06008c, 0x1000_0000),
    (0x060090, 0x0000_201c),
    (0x060094, 0x0000_0100),
    (0x060098, 0x0000_00ff),
    (0x06009c, 0xf0f0_f000),
    (0x0600a0, 0xf0f0_f0f0),
    (0x0600a4, 0x07f0_f0f0),
    (0x0600a8, 0x3200_0818),
    (0x0600ac, 0x4000_2000),
    (0x0600b0, 0x0000_000c),
    (0x0600b4, 0x0100_0000),
    (0x0600b8, 0x0000_0080),
    (0x0600bc, 0x0001_0000),
    (0x0600c0, 0x00b0_e848),
];
