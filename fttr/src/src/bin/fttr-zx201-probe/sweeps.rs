// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Exploratory GPON SerDes/URX/PLOAM sweep diagnostics for ZX279201.

use openwrt_fttr::platform::zte_zx279201::{driver::zx279201_uapi::abi as zx279201, fpp, state};
use std::{
    thread,
    time::{Duration, Instant},
};

pub(super) fn run_sn_listen(
    dev: &zx279201::Zx279201,
    secs: u64,
    init_full: bool,
    clear_tx_dis: bool,
) {
    let prev_dtx = dev.reg_read(fpp::REG_DTX_TX_CFG).expect("read dtx_tx_cfg");
    let prev_rsm = dev
        .reg_read(fpp::REG_RSMCON_0_G_FPP)
        .expect("read rsmcon_0");
    let prev_mopc = dev.reg_read(fpp::REG_MOPC_EN).expect("read mopc_en");
    let prev_rxcfg = dev.reg_read(fpp::REG_URX_RXCFG).expect("read rxcfg");
    let prev_del = dev.reg_read(fpp::REG_URX_DEL_CFG0).expect("read del_cfg0");
    let prev_rogue = dev.reg_read(fpp::REG_ROGUE_CFG0).expect("read rogue_cfg0");
    let prev_ponrst = dev.reg_read(fpp::REG_URX_PONRST).expect("read ponrst");
    let prev_opt = dev
        .reg_read(fpp::REG_OPT_CTRL_CFG)
        .expect("read opt_ctrl_cfg");
    let prev_giant = dev
        .reg_read(fpp::REG_GIANT_FRAME_EN)
        .expect("read giant_frame_en");
    let prev_dba_plm = dev
        .reg_read(fpp::REG_DBA_PLOAM_CTRL)
        .expect("read dba_ploam_ctrl");
    let prev_tmctrl = dev.reg_read(fpp::REG_DBA_TMCTRL).expect("read dba_tmctrl");
    let prev_txdis = dev.reg_read(fpp::REG_OPT_TX_DIS).expect("read opt_tx_dis");
    let prev_dba = fpp::dba_map_state(dev).expect("read dba_map_state");

    let prev_tcont_fe =
        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into()).unwrap_or(0);

    if init_full {
        dev.reg_write(fpp::REG_GIANT_FRAME_EN, 1)
            .expect("write giant_frame_en");
        dev.reg_write(fpp::REG_OPT_CTRL_CFG, 0x0b)
            .expect("write opt_ctrl_cfg");
        dev.reg_write(fpp::REG_URX_DEL_CFG0, 0x2fab_5983)
            .expect("write del_cfg0");
        dev.reg_write(fpp::REG_URX_RXCFG, 0x0000_10ee)
            .expect("write rxcfg=0x10ee");
        dev.reg_write(fpp::REG_ROGUE_CFG0, 0)
            .expect("clear rogue_cfg0");
        let rate = dev.reg_read(fpp::REG_PON_SERDES_RATE).unwrap_or(0);
        if rate & (1 << 25) == 0 {
            let sel = dev.reg_read(fpp::REG_GREG_XGPON_SEL).unwrap_or(0);
            let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, sel | (1 << 11) | (1 << 10));
            let _ = dev.reg_write(fpp::REG_URX_WIN_CFG, 0x301d_211d);
            let _ = dev.reg_write(fpp::REG_URX_PONRST, 0xa640_9939);
            let _ = dev.reg_write(fpp::REG_URX_OPT_RSTCFG, 0x000d_0039);
            let _ = dev.reg_write(fpp::REG_URX_BCDR_RSTCFG, 0x0000_142e);
            let _ = dev.reg_write(fpp::REG_URX_BCDR_SETCFG, 0x0000_1430);
            let _ = dev.reg_write(fpp::REG_URX_PON_201, 0x07fd_07ff);
            let _ = dev.reg_write(fpp::REG_DBA_PLO_BYTE_G2, 0x5601_4700);
            let _ = dev.reg_write(fpp::REG_DBA_PLO_BYTE_G, 0x3101_3100);
            println!("sn_listen: applied 2x oversampled URX profile (rate=0x{rate:08x})");
        }
        let _ = fpp::dba_init_idle_maps(dev);
        dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, 0x11)
            .expect("write dba_ploam_ctrl");
        dev.reg_write(fpp::REG_DBA_TMCTRL, 0x0002_0000)
            .expect("write dba_tmctrl");
        let _ = fpp::set_urx_tcont_entry(dev, fpp::GPON_ALLOC_ID_SN, 0xfe, true);
    }
    if clear_tx_dis {
        dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis & !1)
            .expect("clear opt_tx_dis bit0");
    }

    let active_dtx = if init_full {
        // Set bit5 (tx_bit_order_cfg), bit2 (scren), bit1 (txen); clear bit0 (pondis_soft).
        (prev_dtx | fpp::DtxTxCfg::BIT_ORDER | fpp::DtxTxCfg::BIT_SCREN | fpp::DtxTxCfg::BIT_TXEN)
            & !fpp::DtxTxCfg::BIT_PONDIS_SOFT
    } else {
        (prev_dtx | fpp::DtxTxCfg::BIT_TXEN) & !fpp::DtxTxCfg::BIT_PONDIS_SOFT
    };
    dev.reg_write(fpp::REG_RSMCON_0_G_FPP, fpp::RSMCON_OMCI_HW_CRC)
        .expect("write rsmcon_0=0x11");
    dev.reg_write(fpp::REG_MOPC_EN, 1).expect("write mopc_en=1");
    dev.reg_write(fpp::REG_DTX_TX_CFG, active_dtx)
        .expect("enable dtx");

    // 1. Upstream_Overhead + Extended_Burst_Length + Serial_Number_Mask.
    let oh_res = fpp::send_ploamd(dev, 0xff, 0x01, &fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD, 3);
    thread::sleep(Duration::from_millis(10));
    let mut ext_payload = [0u8; 10];
    ext_payload[0] = fpp::GPON_EXT_BURST_PRE_RANGING;
    ext_payload[1] = fpp::GPON_EXT_BURST_POST_RANGING;
    let ext_res = fpp::send_ploamd(dev, 0xff, 0x14, &ext_payload, 3);
    thread::sleep(Duration::from_millis(50));
    let mask_res = fpp::send_ploamd(dev, 0xff, 0x0c, &[0; 10], 3);
    println!("sn_listen: ploamd oh={oh_res:?} ext={ext_res:?} mask={mask_res:?}");

    // 2. Open periodic 4-entry GPON SN quiet windows (matching Sub_GponRangingWndBuild).
    let sn_map = fpp::build_gpon_discovery_bwmap(fpp::GPON_ALLOC_ID_SN, true);
    let orig_target = prev_dba.inactive_map();
    let supercnt_start = dev.reg_read(fpp::REG_DTX_SUPERCNT).unwrap_or(0);
    let bwm_start = dev.reg_read(fpp::REG_DGTC_BWM_CNT).unwrap_or(0);
    let rxsts_before = dev.reg_read(fpp::REG_URX_RXSTS).unwrap_or(0);
    let alloc_before = dev.reg_read(fpp::REG_UGTC_ALLOC_CNT).unwrap_or(0);
    let bst_before = dev.reg_read(fpp::REG_UGTC_BSTSEOP_CNT).unwrap_or(0);
    let sync_before = dev.reg_read(0x030282).unwrap_or(0);
    let syncf_before = dev.reg_read(0x030284).unwrap_or(0);
    let bip_before = dev.reg_read(0x030270).unwrap_or(0);
    let eom_before = dev.reg_read(0x030a85).unwrap_or(0);
    let tcont_now =
        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into()).unwrap_or(0);
    println!(
        "sn_listen: init dtx=0x{:08x} rxcfg=0x{:08x} opt=0x{:08x} txdis=0x{:08x} tcontFE=0x{:04x} supercnt={supercnt_start} bwm_cnt={bwm_start} eom={eom_before}",
        dev.reg_read(fpp::REG_DTX_TX_CFG).unwrap_or(0),
        dev.reg_read(fpp::REG_URX_RXCFG).unwrap_or(0),
        dev.reg_read(fpp::REG_OPT_CTRL_CFG).unwrap_or(0),
        dev.reg_read(fpp::REG_OPT_TX_DIS).unwrap_or(0),
        tcont_now,
    );
    println!(
        "sn_listen: urx_before rxsts=0x{rxsts_before:08x} alloc={alloc_before} bst={bst_before} sync={sync_before} sync_fail={syncf_before} bip={bip_before} plm_ok={} plm_err={} no_msg={}",
        dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0),
        dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0),
        dev.reg_read(fpp::REG_NO_MESSAGE_CNT).unwrap_or(0),
    );

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut next_qw = Instant::now();
    let mut qw_count = 0u32;
    let mut qw_errs = 0u32;
    let mut count = 0u32;
    let mut seen = std::collections::BTreeSet::new();
    while Instant::now() < deadline {
        if Instant::now() >= next_qw {
            qw_count += 1;
            if init_full {
                let lead = if qw_count % 2 == 0 { 0x18u32 } else { 0x40u32 };
                let _ = dev.reg_write(fpp::REG_URX_PONRST, 0xa600_9939 | (lead << 16));
            }
            if qw_count % 5 == 1 {
                let _ = fpp::send_ploamd(dev, 0xff, 0x01, &fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD, 3);
                let _ = fpp::send_ploamd(dev, 0xff, 0x14, &ext_payload, 3);
                let _ = fpp::send_ploamd(dev, 0xff, 0x0c, &[0; 10], 3);
            }
            if let Err(e) = fpp::dba_commit_gpon_bwmap(dev, &sn_map, 2) {
                qw_errs += 1;
                if qw_errs <= 3 {
                    eprintln!("sn_listen: qw#{qw_count} commit failed: {e}");
                }
            }
            thread::sleep(Duration::from_millis(5));
            next_qw = Instant::now() + Duration::from_millis(100);
        }
        match fpp::poll_ploamu(dev) {
            Ok(Some(e)) => {
                count += 1;
                if let Some((vendor, serial)) = e.serial_number() {
                    let masked = state::format_masked_sn(vendor, serial);
                    let is_new = seen.insert((vendor, serial));
                    if is_new || count <= 10 {
                        println!(
                            "sn_listen: SN {} masked={masked} onu={} actual=0x{:04x} expected=0x{:04x} bit_shift={} af={} ef={} ind=0x{:02x}",
                            if is_new { "NEW" } else { "REP" },
                            e.onu_id,
                            e.actual_start,
                            e.expected_start,
                            e.bit_shift,
                            e.actual_frame,
                            e.expected_frame,
                            e.vendor_ind
                        );
                    }
                } else if count <= 20 {
                    println!(
                        "sn_listen: ploamu qw={} onu={} msg=0x{:02x} sn={} rng={} crc_err={} bs={} af={} ef={} actual=0x{:04x} expected=0x{:04x} rev_onu={} rev_msg=0x{:02x}",
                        qw_count,
                        e.onu_id,
                        e.msg_id,
                        e.is_sn_response,
                        e.is_ranging,
                        e.crc_error,
                        e.bit_shift,
                        e.actual_frame,
                        e.expected_frame,
                        e.actual_start,
                        e.expected_start,
                        e.onu_id.reverse_bits(),
                        e.msg_id.reverse_bits(),
                    );
                }
            }
            Ok(None) => thread::sleep(Duration::from_millis(1)),
            Err(e) => {
                eprintln!("sn_listen: poll error: {e}");
                break;
            }
        }
    }

    let end_dba = fpp::dba_map_state(dev).unwrap_or_default();
    let supercnt_end = dev.reg_read(fpp::REG_DTX_SUPERCNT).unwrap_or(0);
    let bwm_end = dev.reg_read(fpp::REG_DGTC_BWM_CNT).unwrap_or(0);
    let eom_end = dev.reg_read(0x030a85).unwrap_or(0);
    println!(
        "sn_listen: urx_end qw={qw_count} qw_errs={qw_errs} rxsts=0x{:08x} alloc={} bst={} sync={} sync_fail={} bip={} plm_ok={} plm_err={} no_msg={} ugtc_plm={} gem_rx={} bwm_end={bwm_end} eom={eom_end}",
        dev.reg_read(fpp::REG_URX_RXSTS).unwrap_or(0),
        dev.reg_read(fpp::REG_UGTC_ALLOC_CNT).unwrap_or(0),
        dev.reg_read(fpp::REG_UGTC_BSTSEOP_CNT).unwrap_or(0),
        dev.reg_read(0x030282).unwrap_or(0),
        dev.reg_read(0x030284).unwrap_or(0),
        dev.reg_read(0x030270).unwrap_or(0),
        dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0),
        dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0),
        dev.reg_read(fpp::REG_NO_MESSAGE_CNT).unwrap_or(0),
        dev.reg_read(fpp::REG_UGTC_PLOAM_CNT).unwrap_or(0),
        dev.reg_read(0x0302c5).unwrap_or(0),
    );
    // Restore original DBA map, cycle, control, DTX, MOPC, RSM, URX.
    let idle = fpp::GponBwmapItem::idle_end().encode();
    let _ = fpp::dba_set_cbae(dev, false);
    if fpp::dba_bwm_req(dev).is_ok() {
        if fpp::dba_bwm_ack(dev, Duration::from_millis(50)).is_ok() {
            let _ = fpp::dba_map_entry_write(dev, orig_target, 0, idle.0, idle.1);
        }
        let _ = fpp::dba_bwm_opt_done(dev);
    }
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPA_G, prev_dba.cycle_a);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPB_G, prev_dba.cycle_b);
    let _ = dev.reg_write(fpp::REG_DBA_CBAC, prev_dba.cbac & !fpp::DBA_CBAC_SWOVR);
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis);
    let _ = fpp::urx_ind_write(
        dev,
        fpp::URX_TCONT_MEM_ID,
        fpp::GPON_ALLOC_ID_SN.into(),
        prev_tcont_fe,
    );
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, prev_tmctrl);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, prev_dba_plm);
    let _ = dev.reg_write(fpp::REG_URX_PONRST, prev_ponrst);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, prev_rogue);
    let _ = dev.reg_write(fpp::REG_URX_RXCFG, prev_rxcfg);
    let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, prev_del);
    let _ = dev.reg_write(fpp::REG_OPT_CTRL_CFG, prev_opt);
    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, prev_giant);
    let _ = dev.reg_write(fpp::REG_DTX_TX_CFG, prev_dtx);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, prev_mopc);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, prev_rsm);
    println!(
        "sn_listen: done received={count} unique_sn={} supercnt_delta={} end_cbac=0x{:08x} end_cbas=0x{:08x} restored dtx=0x{prev_dtx:08x} rsm=0x{prev_rsm:08x} mopc=0x{prev_mopc:08x}",
        seen.len(),
        supercnt_end.wrapping_sub(supercnt_start),
        end_dba.cbac,
        end_dba.cbas
    );
}

fn test_rxcfg_combo(
    dev: &zx279201::Zx279201,
    label: &str,
    rxcfg: u32,
    delcfg: u32,
    xg_bit8: bool,
    lead: u32,
    secs: u64,
) {
    let prev_xg = dev.reg_read(fpp::REG_GREG_XGPON_SEL).unwrap_or(0);
    let xg_next = if xg_bit8 {
        prev_xg | (1 << 8)
    } else {
        prev_xg & !(1 << 8)
    };
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, xg_next);
    let _ = dev.reg_write(fpp::REG_URX_RXCFG, rxcfg);
    let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, delcfg);
    let _ = dev.reg_write(fpp::REG_URX_PONRST, 0xa600_9939 | (lead << 16));

    let sn_map = fpp::build_gpon_discovery_bwmap(fpp::GPON_ALLOC_ID_SN, true);
    let mut ext_payload = [0u8; 10];
    ext_payload[0] = fpp::GPON_EXT_BURST_PRE_RANGING;
    ext_payload[1] = fpp::GPON_EXT_BURST_POST_RANGING;
    let ok0 = dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0);
    let err0 = dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0);
    let mut good = 0u32;
    let mut bad = 0u32;
    let mut sn_seen = std::collections::BTreeSet::new();
    let mut sample = String::new();

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut next_qw = Instant::now();
    let mut qws = 0u32;
    while Instant::now() < deadline {
        if Instant::now() >= next_qw {
            qws += 1;
            if qws % 4 == 1 {
                let _ = fpp::send_ploamd(dev, 0xff, 0x01, &fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD, 3);
                let _ = fpp::send_ploamd(dev, 0xff, 0x14, &ext_payload, 3);
                let _ = fpp::send_ploamd(dev, 0xff, 0x0c, &[0; 10], 3);
            }
            let _ = fpp::dba_commit_gpon_bwmap(dev, &sn_map, 2);
            thread::sleep(Duration::from_millis(5));
            next_qw = Instant::now() + Duration::from_millis(80);
        }
        while let Ok(Some(e)) = fpp::poll_ploamu(dev) {
            if !e.crc_error {
                good += 1;
                if let Some((vendor, serial)) = e.serial_number() {
                    sn_seen.insert(state::format_masked_sn(vendor, serial));
                }
                if sample.is_empty() {
                    sample = format!("onu={} msg=0x{:02x} bs={}", e.onu_id, e.msg_id, e.bit_shift);
                }
            } else {
                bad += 1;
                if sample.is_empty() {
                    sample = format!(
                        "ERR onu={} msg=0x{:02x} bs={}",
                        e.onu_id, e.msg_id, e.bit_shift
                    );
                }
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    let ok1 = dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0);
    let err1 = dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0);
    println!(
        "sweep {label:22} rxcfg=0x{rxcfg:04x} del=0x{delcfg:08x} xg8={} lead=0x{lead:02x} -> ok_d={} err_d={} good={good} bad={bad} sns={sn_seen:?} {sample}",
        u8::from(xg_bit8),
        ok1.wrapping_sub(ok0),
        err1.wrapping_sub(err0),
    );
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, prev_xg);
}

pub(super) fn run_rxcfg_sweep(dev: &zx279201::Zx279201) {
    let prev_dtx = dev.reg_read(fpp::REG_DTX_TX_CFG).expect("read dtx");
    let prev_rsm = dev.reg_read(fpp::REG_RSMCON_0_G_FPP).expect("read rsm");
    let prev_mopc = dev.reg_read(fpp::REG_MOPC_EN).expect("read mopc");
    let prev_rxcfg = dev.reg_read(fpp::REG_URX_RXCFG).expect("read rxcfg");
    let prev_del = dev.reg_read(fpp::REG_URX_DEL_CFG0).expect("read del");
    let prev_rogue = dev.reg_read(fpp::REG_ROGUE_CFG0).expect("read rogue");
    let prev_ponrst = dev.reg_read(fpp::REG_URX_PONRST).expect("read ponrst");
    let prev_opt = dev.reg_read(fpp::REG_OPT_CTRL_CFG).expect("read opt");
    let prev_giant = dev.reg_read(fpp::REG_GIANT_FRAME_EN).expect("read giant");
    let prev_dba_plm = dev.reg_read(fpp::REG_DBA_PLOAM_CTRL).expect("read dba_plm");
    let prev_tmctrl = dev.reg_read(fpp::REG_DBA_TMCTRL).expect("read tmctrl");
    let prev_txdis = dev.reg_read(fpp::REG_OPT_TX_DIS).expect("read txdis");
    let prev_dba = fpp::dba_map_state(dev).expect("read dba");
    let prev_xg = dev.reg_read(fpp::REG_GREG_XGPON_SEL).expect("read xg");
    let prev_tcont_fe =
        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into()).unwrap_or(0);

    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, 1);
    let _ = dev.reg_write(fpp::REG_OPT_CTRL_CFG, 0x0b);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, 0);
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, prev_xg | (1 << 11) | (1 << 10));
    let _ = dev.reg_write(fpp::REG_URX_WIN_CFG, 0x301d_211d);
    let _ = dev.reg_write(fpp::REG_URX_OPT_RSTCFG, 0x000d_0039);
    let _ = dev.reg_write(fpp::REG_URX_BCDR_RSTCFG, 0x0000_142e);
    let _ = dev.reg_write(fpp::REG_URX_BCDR_SETCFG, 0x0000_1430);
    let _ = dev.reg_write(fpp::REG_URX_PON_201, 0x07fd_07ff);
    let _ = dev.reg_write(fpp::REG_DBA_PLO_BYTE_G2, 0x5601_4700);
    let _ = dev.reg_write(fpp::REG_DBA_PLO_BYTE_G, 0x3101_3100);
    let _ = fpp::dba_init_idle_maps(dev);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, 0x11);
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, 0x0002_0000);
    let _ = fpp::set_urx_tcont_entry(dev, fpp::GPON_ALLOC_ID_SN, 0xfe, true);
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis & !1);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, fpp::RSMCON_OMCI_HW_CRC);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, 1);
    let _ = dev.reg_write(
        fpp::REG_DTX_TX_CFG,
        (prev_dtx | fpp::DtxTxCfg::BIT_ORDER | fpp::DtxTxCfg::BIT_SCREN | fpp::DtxTxCfg::BIT_TXEN)
            & !fpp::DtxTxCfg::BIT_PONDIS_SOFT,
    );

    for &(label, rxcfg, delcfg, xg8, lead) in &[
        ("0xee_strict_l40", 0x00ee, 0x0fab_5983, false, 0x40),
        ("0xee_1err_l40", 0x00ee, 0x2fab_5983, false, 0x40),
        ("0x6e_1err_l40", 0x006e, 0x2fab_5983, false, 0x40),
        ("0x6e_1err_xg8_l40", 0x006e, 0x2fab_5983, true, 0x40),
        ("0x0e_1err_l40", 0x000e, 0x2fab_5983, false, 0x40),
        ("0xee_1err_l18", 0x00ee, 0x2fab_5983, false, 0x18),
        ("0x6e_1err_l18", 0x006e, 0x2fab_5983, false, 0x18),
        ("0x8e_1err_l18", 0x008e, 0x2fab_5983, false, 0x18),
    ] {
        test_rxcfg_combo(dev, label, rxcfg, delcfg, xg8, lead, 2);
    }

    let _ = fpp::dba_set_cbae(dev, false);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPA_G, prev_dba.cycle_a);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPB_G, prev_dba.cycle_b);
    let _ = dev.reg_write(fpp::REG_DBA_CBAC, prev_dba.cbac & !fpp::DBA_CBAC_SWOVR);
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis);
    let _ = fpp::urx_ind_write(
        dev,
        fpp::URX_TCONT_MEM_ID,
        fpp::GPON_ALLOC_ID_SN.into(),
        prev_tcont_fe,
    );
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, prev_tmctrl);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, prev_dba_plm);
    let _ = dev.reg_write(fpp::REG_URX_PONRST, prev_ponrst);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, prev_rogue);
    let _ = dev.reg_write(fpp::REG_URX_RXCFG, prev_rxcfg);
    let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, prev_del);
    let _ = dev.reg_write(fpp::REG_OPT_CTRL_CFG, prev_opt);
    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, prev_giant);
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, prev_xg);
    let _ = dev.reg_write(fpp::REG_DTX_TX_CFG, prev_dtx);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, prev_mopc);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, prev_rsm);
}

fn test_rx_diag_case(
    dev: &zx279201::Zx279201,
    label: &str,
    rxcfg: u32,
    delcfg: u32,
    xg_sel: u32,
    opt_ctrl: u32,
    oh: &[u8; 10],
    t3_pre: u8,
    lead: u32,
) {
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, xg_sel);
    let _ = dev.reg_write(fpp::REG_OPT_CTRL_CFG, opt_ctrl);
    let _ = dev.reg_write(fpp::REG_URX_RXCFG, rxcfg);
    let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, delcfg);
    let _ = dev.reg_write(fpp::REG_URX_PONRST, 0xa600_9939 | (lead << 16));

    let sn_map = fpp::build_gpon_discovery_bwmap(fpp::GPON_ALLOC_ID_SN, true);
    let mut ext_payload = [0u8; 10];
    ext_payload[0] = t3_pre;
    ext_payload[1] = 0x20;
    let ok0 = dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0);
    let err0 = dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0);
    let d0 = dev.reg_read(0x030261).unwrap_or(0);
    let mut good = 0u32;
    let mut bad = 0u32;
    let mut sn_seen = std::collections::BTreeSet::new();
    let mut ff01 = 0u32;
    let mut sample = String::new();

    let deadline = Instant::now() + Duration::from_millis(1600);
    let mut next_qw = Instant::now();
    let mut qws = 0u32;
    while Instant::now() < deadline {
        if Instant::now() >= next_qw {
            qws += 1;
            if qws % 4 == 1 {
                let _ = fpp::send_ploamd(dev, 0xff, 0x01, oh, 3);
                let _ = fpp::send_ploamd(dev, 0xff, 0x14, &ext_payload, 3);
                let _ = fpp::send_ploamd(dev, 0xff, 0x0c, &[0; 10], 3);
            }
            let _ = fpp::dba_commit_gpon_bwmap(dev, &sn_map, 4);
            thread::sleep(Duration::from_millis(5));
            next_qw = Instant::now() + Duration::from_millis(75);
        }
        while let Ok(Some(e)) = fpp::poll_ploamu(dev) {
            if e.onu_id == 0xff && e.msg_id == 0x01 {
                ff01 += 1;
            }
            let ascii_v = e.payload[0..4]
                .iter()
                .filter(|b| b.is_ascii_uppercase())
                .count();
            if !e.crc_error {
                good += 1;
                if let Some((vendor, serial)) = e.serial_number() {
                    sn_seen.insert(state::format_masked_sn(vendor, serial));
                }
                sample = format!(
                    "GOOD onu={} msg=0x{:02x} av={ascii_v} bs={}",
                    e.onu_id, e.msg_id, e.bit_shift
                );
            } else {
                bad += 1;
                if sample.is_empty() || (e.onu_id == 0xff && e.msg_id == 0x01) {
                    sample = format!(
                        "onu=0x{:02x} msg=0x{:02x} av={ascii_v} bs={} act=0x{:04x} ind=0x{:02x}",
                        e.onu_id, e.msg_id, e.bit_shift, e.actual_start, e.vendor_ind
                    );
                }
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    let ok1 = dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0);
    let err1 = dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0);
    let d1 = dev.reg_read(0x030261).unwrap_or(0);
    let sync_d = (d1 >> 24).wrapping_sub(d0 >> 24) & 0xff;
    println!(
        "diag {label:20} -> sync_d={sync_d:2} ok_d={:2} err_d={:2} good={good:2} bad={bad:2} ff01={ff01} sns={sn_seen:?} {sample}",
        ok1.wrapping_sub(ok0),
        err1.wrapping_sub(err0),
    );
}

pub(super) fn run_rx_diag(dev: &zx279201::Zx279201) {
    let prev_dtx = dev.reg_read(fpp::REG_DTX_TX_CFG).expect("read dtx");
    let prev_rsm = dev.reg_read(fpp::REG_RSMCON_0_G_FPP).expect("read rsm");
    let prev_mopc = dev.reg_read(fpp::REG_MOPC_EN).expect("read mopc");
    let prev_rxcfg = dev.reg_read(fpp::REG_URX_RXCFG).expect("read rxcfg");
    let prev_del = dev.reg_read(fpp::REG_URX_DEL_CFG0).expect("read del");
    let prev_rogue = dev.reg_read(fpp::REG_ROGUE_CFG0).expect("read rogue");
    let prev_ponrst = dev.reg_read(fpp::REG_URX_PONRST).expect("read ponrst");
    let prev_opt = dev.reg_read(fpp::REG_OPT_CTRL_CFG).expect("read opt");
    let prev_giant = dev.reg_read(fpp::REG_GIANT_FRAME_EN).expect("read giant");
    let prev_dba_plm = dev.reg_read(fpp::REG_DBA_PLOAM_CTRL).expect("read dba_plm");
    let prev_tmctrl = dev.reg_read(fpp::REG_DBA_TMCTRL).expect("read tmctrl");
    let prev_txdis = dev.reg_read(fpp::REG_OPT_TX_DIS).expect("read txdis");
    let prev_dba = fpp::dba_map_state(dev).expect("read dba");
    let prev_xg = dev.reg_read(fpp::REG_GREG_XGPON_SEL).expect("read xg");
    let prev_tcont_fe =
        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into()).unwrap_or(0);

    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, 1);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, 0);
    let _ = dev.reg_write(fpp::REG_URX_WIN_CFG, 0x301d_211d);
    let _ = dev.reg_write(fpp::REG_URX_OPT_RSTCFG, 0x000d_0039);
    let _ = dev.reg_write(fpp::REG_URX_BCDR_RSTCFG, 0x0000_142e);
    let _ = dev.reg_write(fpp::REG_URX_BCDR_SETCFG, 0x0000_1430);
    let _ = dev.reg_write(fpp::REG_URX_PON_201, 0x07fd_07ff);
    let _ = dev.reg_write(fpp::REG_DBA_PLO_BYTE_G2, 0x5601_4700);
    let _ = dev.reg_write(fpp::REG_DBA_PLO_BYTE_G, 0x3101_3100);
    let _ = fpp::dba_init_idle_maps(dev);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, 0x11);
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, 0x0002_0000);
    let _ = fpp::set_urx_tcont_entry(dev, fpp::GPON_ALLOC_ID_SN, 0xfe, true);
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis & !1);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, fpp::RSMCON_OMCI_HW_CRC);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, 1);
    let _ = dev.reg_write(
        fpp::REG_DTX_TX_CFG,
        (prev_dtx | fpp::DtxTxCfg::BIT_ORDER | fpp::DtxTxCfg::BIT_SCREN | fpp::DtxTxCfg::BIT_TXEN)
            & !fpp::DtxTxCfg::BIT_PONDIS_SOFT,
    );

    let oh_z = [0x20, 0x00, 0x00, 0xaa, 0xab, 0x59, 0x83, 0x00, 0x00, 0x00];
    let oh_default = fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD;
    let xg_base = prev_xg | (1 << 11) | (1 << 10);

    test_rx_diag_case(
        dev,
        "oh0_t3_28_s_ee",
        0x00ee,
        0x0fab_5983,
        xg_base,
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "oh0_t3_28_1_ee",
        0x00ee,
        0x2fab_5983,
        xg_base,
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "oh0_t3_28_1_e6_nods",
        0x00e6,
        0x2fab_5983,
        xg_base,
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "oh0_t3_28_1_6e",
        0x006e,
        0x2fab_5983,
        xg_base,
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "oh0_t3_28_1_xg23",
        0x00ee,
        0x2fab_5983,
        xg_base | (1 << 23),
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "oh0_t3_28_1_opt8",
        0x00ee,
        0x2fab_5983,
        xg_base,
        0x08,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "oh20_t3_28_1_ee",
        0x00ee,
        0x2fab_5983,
        xg_base,
        0x0b,
        &oh_default,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "oh0_t3_28_delrev",
        0x00ee,
        0x0fc1_9ad5,
        xg_base,
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "oh0_t3_77_1_ee_l60",
        0x00ee,
        0x2fab_5983,
        xg_base,
        0x0b,
        &oh_z,
        0x77,
        0x60,
    );
    test_rx_diag_case(
        dev,
        "oh0_t3_28_1_ee_l28",
        0x00ee,
        0x2fab_5983,
        xg_base,
        0x0b,
        &oh_z,
        0x28,
        0x28,
    );

    let _ = fpp::dba_set_cbae(dev, false);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPA_G, prev_dba.cycle_a);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPB_G, prev_dba.cycle_b);
    let _ = dev.reg_write(fpp::REG_DBA_CBAC, prev_dba.cbac & !fpp::DBA_CBAC_SWOVR);
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis);
    let _ = fpp::urx_ind_write(
        dev,
        fpp::URX_TCONT_MEM_ID,
        fpp::GPON_ALLOC_ID_SN.into(),
        prev_tcont_fe,
    );
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, prev_tmctrl);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, prev_dba_plm);
    let _ = dev.reg_write(fpp::REG_URX_PONRST, prev_ponrst);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, prev_rogue);
    let _ = dev.reg_write(fpp::REG_URX_RXCFG, prev_rxcfg);
    let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, prev_del);
    let _ = dev.reg_write(fpp::REG_OPT_CTRL_CFG, prev_opt);
    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, prev_giant);
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, prev_xg);
    let _ = dev.reg_write(fpp::REG_DTX_TX_CFG, prev_dtx);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, prev_mopc);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, prev_rsm);
}

pub(super) fn run_laser_ab(dev: &zx279201::Zx279201) {
    let prev_dtx = dev.reg_read(fpp::REG_DTX_TX_CFG).expect("read dtx");
    let prev_rsm = dev.reg_read(fpp::REG_RSMCON_0_G_FPP).expect("read rsm");
    let prev_mopc = dev.reg_read(fpp::REG_MOPC_EN).expect("read mopc");
    let prev_rxcfg = dev.reg_read(fpp::REG_URX_RXCFG).expect("read rxcfg");
    let prev_del = dev.reg_read(fpp::REG_URX_DEL_CFG0).expect("read del");
    let prev_rogue = dev.reg_read(fpp::REG_ROGUE_CFG0).expect("read rogue");
    let prev_ponrst = dev.reg_read(fpp::REG_URX_PONRST).expect("read ponrst");
    let prev_opt = dev.reg_read(fpp::REG_OPT_CTRL_CFG).expect("read opt");
    let prev_giant = dev.reg_read(fpp::REG_GIANT_FRAME_EN).expect("read giant");
    let prev_dba_plm = dev.reg_read(fpp::REG_DBA_PLOAM_CTRL).expect("read dba_plm");
    let prev_tmctrl = dev.reg_read(fpp::REG_DBA_TMCTRL).expect("read tmctrl");
    let prev_txdis = dev.reg_read(fpp::REG_OPT_TX_DIS).expect("read txdis");
    let prev_dba = fpp::dba_map_state(dev).expect("read dba");
    let prev_xg = dev.reg_read(fpp::REG_GREG_XGPON_SEL).expect("read xg");
    let prev_tcont_fe =
        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into()).unwrap_or(0);

    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, 1);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, 0);
    let _ = dev.reg_write(fpp::REG_URX_WIN_CFG, 0x301d_211d);
    let _ = dev.reg_write(fpp::REG_URX_OPT_RSTCFG, 0x000d_0039);
    let _ = dev.reg_write(fpp::REG_URX_BCDR_RSTCFG, 0x0000_142e);
    let _ = dev.reg_write(fpp::REG_URX_BCDR_SETCFG, 0x0000_1430);
    let _ = dev.reg_write(fpp::REG_URX_PON_201, 0x07fd_07ff);
    let _ = dev.reg_write(fpp::REG_DBA_PLO_BYTE_G2, 0x5601_4700);
    let _ = dev.reg_write(fpp::REG_DBA_PLO_BYTE_G, 0x3101_3100);
    let _ = fpp::dba_init_idle_maps(dev);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, 0x11);
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, 0x0002_0000);
    let _ = fpp::set_urx_tcont_entry(dev, fpp::GPON_ALLOC_ID_SN, 0xfe, true);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, fpp::RSMCON_OMCI_HW_CRC);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, 1);

    let oh_z = [0x20, 0x00, 0x00, 0xaa, 0xab, 0x59, 0x83, 0x00, 0x00, 0x00];
    let xg_2x = prev_xg | (1 << 11) | (1 << 10);
    let xg_1x = prev_xg & !((1 << 11) | (1 << 10));

    let _ = xg_1x;
    // Warm up with dtx=0x26 for ~1s so ONUs reach O3.
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis & !1);
    let _ = dev.reg_write(fpp::REG_DTX_TX_CFG, 0x26);
    for _ in 0..4 {
        let _ = fpp::send_ploamd(dev, 0xff, 0x01, &oh_z, 3);
        let mut ext = [0u8; 10];
        ext[0] = 0x28;
        ext[1] = 0x20;
        let _ = fpp::send_ploamd(dev, 0xff, 0x14, &ext, 3);
        let _ = fpp::send_ploamd(dev, 0xff, 0x0c, &[0; 10], 3);
        thread::sleep(Duration::from_millis(250));
    }

    // 1. Delimiter control test (real vs inverted vs fake 0xdeadbe)
    test_rx_diag_case(
        dev,
        "W_del_real_ee",
        0x00ee,
        0x0fab_5983,
        xg_2x,
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "W_del_inv_ee",
        0x00ee,
        0x0f54_a67c,
        xg_2x,
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    test_rx_diag_case(
        dev,
        "W_del_fake_ee",
        0x00ee,
        0x0fde_adbe,
        xg_2x,
        0x0b,
        &oh_z,
        0x28,
        0x40,
    );
    // 2. rxcfg bit-order + descrambler + xg8 sweep (strict 0xab5983)
    for &(label, rxcfg, xg, t3, lead) in &[
        ("W_str_0x6e", 0x006e, xg_2x, 0x28, 0x40),
        ("W_str_0x8e", 0x008e, xg_2x, 0x28, 0x40),
        ("W_str_0x0e", 0x000e, xg_2x, 0x28, 0x40),
        ("W_str_0xee_xg8", 0x00ee, xg_2x | (1 << 8), 0x28, 0x40),
        ("W_str_0x6e_xg8", 0x006e, xg_2x | (1 << 8), 0x28, 0x40),
        ("W_str_0xe6_nods", 0x00e6, xg_2x, 0x28, 0x40),
        ("W_str_0x66_nods", 0x0066, xg_2x, 0x28, 0x40),
        ("W_str_ee_l18", 0x00ee, xg_2x, 0x28, 0x18),
        ("W_str_ee_t3_77", 0x00ee, xg_2x, 0x77, 0x40),
    ] {
        test_rx_diag_case(dev, label, rxcfg, 0x0fab_5983, xg, 0x0b, &oh_z, t3, lead);
    }

    let _ = fpp::dba_set_cbae(dev, false);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPA_G, prev_dba.cycle_a);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPB_G, prev_dba.cycle_b);
    let _ = dev.reg_write(fpp::REG_DBA_CBAC, prev_dba.cbac & !fpp::DBA_CBAC_SWOVR);
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis);
    let _ = fpp::urx_ind_write(
        dev,
        fpp::URX_TCONT_MEM_ID,
        fpp::GPON_ALLOC_ID_SN.into(),
        prev_tcont_fe,
    );
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, prev_tmctrl);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, prev_dba_plm);
    let _ = dev.reg_write(fpp::REG_URX_PONRST, prev_ponrst);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, prev_rogue);
    let _ = dev.reg_write(fpp::REG_URX_RXCFG, prev_rxcfg);
    let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, prev_del);
    let _ = dev.reg_write(fpp::REG_OPT_CTRL_CFG, prev_opt);
    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, prev_giant);
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, prev_xg);
    let _ = dev.reg_write(fpp::REG_DTX_TX_CFG, prev_dtx);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, prev_mopc);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, prev_rsm);
}

fn detect_sn_header(e: &fpp::PloamuEntry) -> String {
    let mut raw = [0u8; 12];
    raw[0] = e.onu_id;
    raw[1] = e.msg_id;
    raw[2..12].copy_from_slice(&e.payload);
    // Check 1x, inverted, bit-reversed, and 2x-doubled presence of 0xFF 0x01.
    let val = u128::from_be_bytes([
        0, 0, 0, 0, raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7], raw[8], raw[9],
        raw[10], raw[11],
    ]);
    for shift in 0..80 {
        let w = ((val >> shift) & 0xffff) as u16;
        if w == 0xff01 {
            return format!("FOUND_FF01@bit{shift}");
        }
        if w == 0x00fe {
            return format!("FOUND_INV_FF01@bit{shift}");
        }
    }
    let rev_raw: [u8; 12] = raw.map(u8::reverse_bits);
    let rval = u128::from_be_bytes([
        0,
        0,
        0,
        0,
        rev_raw[0],
        rev_raw[1],
        rev_raw[2],
        rev_raw[3],
        rev_raw[4],
        rev_raw[5],
        rev_raw[6],
        rev_raw[7],
        rev_raw[8],
        rev_raw[9],
        rev_raw[10],
        rev_raw[11],
    ]);
    for shift in 0..80 {
        let w = ((rval >> shift) & 0xffff) as u16;
        if w == 0xff01 {
            return format!("FOUND_REV_FF01@bit{shift}");
        }
    }
    let ones: u32 = raw.iter().map(|b| b.count_ones()).sum();
    format!("no_ff01(ones={ones}/96,h={:02x}{:02x})", raw[0], raw[1])
}

pub(super) fn run_mode1x_test(dev: &zx279201::Zx279201) {
    let prev_dtx = dev.reg_read(fpp::REG_DTX_TX_CFG).expect("read dtx");
    let prev_rsm = dev.reg_read(fpp::REG_RSMCON_0_G_FPP).expect("read rsm");
    let prev_mopc = dev.reg_read(fpp::REG_MOPC_EN).expect("read mopc");
    let prev_rxcfg = dev.reg_read(fpp::REG_URX_RXCFG).expect("read rxcfg");
    let prev_del = dev.reg_read(fpp::REG_URX_DEL_CFG0).expect("read del");
    let prev_win = dev.reg_read(fpp::REG_URX_WIN_CFG).expect("read win");
    let prev_ponrst = dev.reg_read(fpp::REG_URX_PONRST).expect("read ponrst");
    let prev_rogue = dev.reg_read(fpp::REG_ROGUE_CFG0).expect("read rogue");
    let prev_opt = dev.reg_read(fpp::REG_OPT_CTRL_CFG).expect("read opt");
    let prev_giant = dev.reg_read(fpp::REG_GIANT_FRAME_EN).expect("read giant");
    let prev_dba_plm = dev.reg_read(fpp::REG_DBA_PLOAM_CTRL).expect("read dba_plm");
    let prev_tmctrl = dev.reg_read(fpp::REG_DBA_TMCTRL).expect("read tmctrl");
    let prev_txdis = dev.reg_read(fpp::REG_OPT_TX_DIS).expect("read txdis");
    let prev_dba = fpp::dba_map_state(dev).expect("read dba");
    let prev_xg = dev.reg_read(fpp::REG_GREG_XGPON_SEL).expect("read xg");
    let prev_tcont_fe =
        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into()).unwrap_or(0);

    // Switch PON SerDes to 1.244G native mode (8221 revision).
    let _ = dev.reg_write(0x060054, 0x0020_0100);
    let _ = dev.reg_write(0x060048, 0x071c_eb2a);
    let _ = dev.reg_write(0x06004c, 0x6200_2200);
    let _ = dev.reg_write(0x0600c0, 0x0091_e048);
    let _ = dev.reg_write(0x060054, 0x0020_0101);
    thread::sleep(Duration::from_millis(20));
    println!(
        "mode1x: pll=0x{:08x} rx=0x{:08x}",
        dev.reg_read(fpp::REG_PON_SERDES_PLL).unwrap_or(0),
        dev.reg_read(fpp::REG_PON_SERDES_RX).unwrap_or(0)
    );

    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, 1);
    let _ = dev.reg_write(fpp::REG_OPT_CTRL_CFG, 0x0b);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, 0);
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, prev_xg & !((1 << 11) | (1 << 10)));
    let _ = dev.reg_write(fpp::REG_URX_WIN_CFG, 0x2f29_ffff);
    let _ = dev.reg_write(fpp::REG_URX_PONRST, 0x9022_8300);
    let _ = fpp::dba_init_idle_maps(dev);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, 0x11);
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, 0x0002_0000);
    let _ = fpp::set_urx_tcont_entry(dev, fpp::GPON_ALLOC_ID_SN, 0xfe, true);
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis & !1);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, fpp::RSMCON_OMCI_HW_CRC);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, 1);
    let _ = dev.reg_write(
        fpp::REG_DTX_TX_CFG,
        (prev_dtx | fpp::DtxTxCfg::BIT_ORDER | fpp::DtxTxCfg::BIT_SCREN | fpp::DtxTxCfg::BIT_TXEN)
            & !fpp::DtxTxCfg::BIT_PONDIS_SOFT,
    );

    let oh_z = [0x20, 0x00, 0x00, 0xaa, 0xab, 0x59, 0x83, 0x00, 0x00, 0x00];
    let mut ext = [0u8; 10];
    ext[0] = 0x28;
    ext[1] = 0x20;
    let sn_map = fpp::build_gpon_discovery_bwmap(fpp::GPON_ALLOC_ID_SN, true);

    for &(label, rxcfg, delcfg) in &[
        ("1x_0xee_strict", 0x00ee, 0x0fab_5983),
        ("1x_0x6e_strict", 0x006e, 0x0fab_5983),
        ("1x_0xee_1err", 0x00ee, 0x2fab_5983),
        ("1x_0x6e_1err", 0x006e, 0x2fab_5983),
        ("1x_0x0e_1err", 0x000e, 0x2fab_5983),
        ("1x_0x8e_1err", 0x008e, 0x2fab_5983),
    ] {
        let _ = dev.reg_write(fpp::REG_URX_RXCFG, rxcfg);
        let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, delcfg);
        let ok0 = dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0);
        let err0 = dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0);
        let mut good = 0u32;
        let mut bad = 0u32;
        let mut hits = Vec::new();
        let mut sns = std::collections::BTreeSet::new();
        let deadline = Instant::now() + Duration::from_millis(2500);
        let mut next_qw = Instant::now();
        let mut qws = 0u32;
        while Instant::now() < deadline {
            if Instant::now() >= next_qw {
                qws += 1;
                if qws % 4 == 1 {
                    let _ = fpp::send_ploamd(dev, 0xff, 0x01, &oh_z, 3);
                    let _ = fpp::send_ploamd(dev, 0xff, 0x14, &ext, 3);
                    let _ = fpp::send_ploamd(dev, 0xff, 0x0c, &[0; 10], 3);
                }
                let _ = fpp::dba_commit_gpon_bwmap(dev, &sn_map, 4);
                thread::sleep(Duration::from_millis(5));
                next_qw = Instant::now() + Duration::from_millis(75);
            }
            while let Ok(Some(e)) = fpp::poll_ploamu(dev) {
                if !e.crc_error {
                    good += 1;
                    if let Some((vendor, serial)) = e.serial_number() {
                        sns.insert(state::format_masked_sn(vendor, serial));
                    }
                } else {
                    bad += 1;
                }
                if hits.len() < 3 {
                    hits.push(format!(
                        "{}({})",
                        detect_sn_header(&e),
                        if e.crc_error { "E" } else { "OK" }
                    ));
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        let ok1 = dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0);
        let err1 = dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0);
        println!(
            "mode1x {label:16} -> ok_d={:2} err_d={:2} good={good:2} bad={bad:2} sns={sns:?} hits={hits:?}",
            ok1.wrapping_sub(ok0),
            err1.wrapping_sub(err0),
        );
    }

    // Restore 2x SerDes profile (mode_gpon_syn_cfg_201) + all registers.
    let _ = fpp::dba_set_cbae(dev, false);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPA_G, prev_dba.cycle_a);
    let _ = dev.reg_write(fpp::REG_DBA_CYCMAPB_G, prev_dba.cycle_b);
    let _ = dev.reg_write(fpp::REG_DBA_CBAC, prev_dba.cbac & !fpp::DBA_CBAC_SWOVR);
    let _ = dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis);
    let _ = fpp::urx_ind_write(
        dev,
        fpp::URX_TCONT_MEM_ID,
        fpp::GPON_ALLOC_ID_SN.into(),
        prev_tcont_fe,
    );
    let _ = dev.reg_write(fpp::REG_DBA_TMCTRL, prev_tmctrl);
    let _ = dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, prev_dba_plm);
    let _ = dev.reg_write(fpp::REG_URX_PONRST, prev_ponrst);
    let _ = dev.reg_write(fpp::REG_URX_WIN_CFG, prev_win);
    let _ = dev.reg_write(fpp::REG_ROGUE_CFG0, prev_rogue);
    let _ = dev.reg_write(fpp::REG_URX_RXCFG, prev_rxcfg);
    let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, prev_del);
    let _ = dev.reg_write(fpp::REG_OPT_CTRL_CFG, prev_opt);
    let _ = dev.reg_write(fpp::REG_GIANT_FRAME_EN, prev_giant);
    let _ = dev.reg_write(fpp::REG_GREG_XGPON_SEL, prev_xg);
    let _ = dev.reg_write(fpp::REG_DTX_TX_CFG, prev_dtx);
    let _ = dev.reg_write(fpp::REG_MOPC_EN, prev_mopc);
    let _ = dev.reg_write(fpp::REG_RSMCON_0_G_FPP, prev_rsm);
    let _ = dev.reg_write(0x060054, 0x0020_0100);
    let _ = dev.reg_write(0x060048, 0x0f1c_eb2a);
    let _ = dev.reg_write(0x06004c, 0x6000_2200);
    let _ = dev.reg_write(0x0600c0, 0x0091_e040);
    let _ = dev.reg_write(0x060054, 0x0020_0101);
}
