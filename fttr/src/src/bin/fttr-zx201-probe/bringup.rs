// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Standalone GPON bring-up, OMCI round-trip, and GEM ARP test harness.

use super::gem_arp;
use openwrt_fttr::platform::zte_zx279201::{driver::zx279201_uapi::abi as zx279201, fpp, state};
use std::{
    io, thread,
    time::{Duration, Instant},
};

fn omci_req_wait(
    dev: &zx279201::Zx279201,
    onu_id: u8,
    tid: &mut u16,
    mt: u8,
    me_class: u16,
    me_inst: u16,
    body: [u8; 32],
    timeout_ms: u64,
) -> Option<(u16, u8, u16, u16, [u8; 32], bool)> {
    use openwrt_fttr::pon_engine::omci::wire::BaselineFrame;

    let my_tid = *tid;
    *tid = tid.wrapping_add(1) | 0x8000;
    let frame = BaselineFrame::new(my_tid, mt, me_class, me_inst, body);
    let full = frame.to_bytes();
    let mut hw_pdu = [0u8; fpp::OMCI_HW_CRC_PDU_LEN];
    hw_pdu.copy_from_slice(&full[..fpp::OMCI_HW_CRC_PDU_LEN]);
    hw_pdu[40..44].copy_from_slice(&0x0000_0028u32.to_be_bytes());
    let wire = fpp::encode_omci_eth_frame(&hw_pdu);
    dev.tx_frame(zx279201::TPID_OMCI, u16::from(onu_id), &wire)
        .ok()?;
    let dl = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < dl {
        match dev.rx_frame() {
            Ok(Some((tpid, tag, data))) => {
                if tpid != zx279201::TPID_OMCI || tag != u16::from(onu_id) {
                    continue;
                }
                if data.len() < fpp::OMCI_CPU_HDR_LEN + fpp::OMCI_HW_CRC_PDU_LEN {
                    continue;
                }
                let pdu = &data[fpp::OMCI_CPU_HDR_LEN..];
                let rx_tid = u16::from_be_bytes([pdu[0], pdu[1]]);
                if rx_tid != my_tid {
                    continue;
                }
                let rx_mt = pdu[2];
                let rx_cls = u16::from_be_bytes([pdu[4], pdu[5]]);
                let rx_inst = u16::from_be_bytes([pdu[6], pdu[7]]);
                let mut rx_body = [0u8; 32];
                rx_body.copy_from_slice(&pdu[8..40]);
                let sw_crc = pdu.len() >= 48 && BaselineFrame::from_bytes(pdu).is_ok();
                return Some((rx_tid, rx_mt, rx_cls, rx_inst, rx_body, sw_crc));
            }
            Ok(None) => thread::sleep(Duration::from_millis(1)),
            Err(_) => return None,
        }
    }
    None
}

pub(super) struct Bringup {
    pub secs: u64,
    pub max_onus: usize,
    pub omcc_only: bool,
    pub rxcfg_val: u32,
    pub steady_probe: bool,
    pub gem_test: bool,
}

#[derive(Default)]
struct BringupState {
    assigned_ids: Vec<u8>,
    online_ids: Vec<u8>,
    // The directed run snapshots only the one slot it assigns.
    saved_slot: Option<[(u16, u32, u32); 2]>,
}

pub(super) fn run_bringup(
    dev: &zx279201::Zx279201,
    options: Bringup,
    arp: Option<&gem_arp::Probe>,
) -> io::Result<()> {
    let prev_dba = fpp::dba_map_state(dev)?;
    let prev_dtx = dev.reg_read(fpp::REG_DTX_TX_CFG)?;
    let prev_txdis = dev.reg_read(fpp::REG_OPT_TX_DIS)?;
    let prev_xg = dev.reg_read(fpp::REG_GREG_XGPON_SEL)?;
    let restore = [
        fpp::REG_DBA_TMCTRL,
        fpp::REG_DBA_PLOAM_CTRL,
        fpp::REG_URX_PONRST,
        fpp::REG_URX_WIN_CFG,
        fpp::REG_URX_TRDIS,
        fpp::REG_ROGUE_CFG0,
        fpp::REG_URX_RXCFG,
        fpp::REG_URX_DEL_CFG0,
        fpp::REG_OPT_CTRL_CFG,
        fpp::REG_GIANT_FRAME_EN,
        fpp::REG_MOPC_EN,
        fpp::REG_RSMCON_0_G_FPP,
    ]
    .into_iter()
    .map(|addr| Ok((addr, dev.reg_read(addr)?)))
    .collect::<io::Result<Vec<_>>>()?;
    let prev_tcont_fe =
        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into())?;
    let mut state = BringupState::default();
    let result = run_bringup_active(dev, options, arp, &mut state, prev_dtx, prev_txdis, prev_xg);

    let mut cleanup_error = None;
    let mut restore_result = |result: io::Result<()>| {
        if let Err(e) = result {
            cleanup_error.get_or_insert(e);
        }
    };
    if arp.is_some() {
        for &id in &state.assigned_ids {
            restore_result(fpp::send_ploamd(dev, id, 0x05, &[0; 10], 3).map(|_| ()));
        }
    } else {
        restore_result(fpp::send_ploamd(dev, 0xff, 0x05, &[0; 10], 3).map(|_| ()));
    }
    restore_result(fpp::dba_set_cbae(dev, false));
    let dtx_restored = if arp.is_some() {
        restore_result(dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis | 1));
        let restored = dev.reg_write(fpp::REG_DTX_TX_CFG, prev_dtx);
        let ok = restored.is_ok();
        restore_result(restored);
        ok
    } else {
        restore_result(dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis));
        false
    };
    if let Some(entries) = state.saved_slot {
        for (tag, tcont, ursm) in entries {
            restore_result(fpp::urx_ind_write(
                dev,
                fpp::URX_TCONT_MEM_ID,
                tag.into(),
                tcont,
            ));
            restore_result(fpp::ursm_ind_write(dev, 1, tag.into(), ursm));
        }
    } else if arp.is_none() {
        for &id in &state.assigned_ids {
            for tag in [u16::from(id), fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(id)] {
                restore_result(fpp::set_gem_dest(dev, tag, fpp::URSM_DEST_DROP));
                restore_result(fpp::set_urx_tcont_entry(dev, tag, id, false));
            }
        }
    }
    restore_result(dev.reg_write(fpp::REG_DBA_CYCMAPA_G, prev_dba.cycle_a));
    restore_result(dev.reg_write(fpp::REG_DBA_CYCMAPB_G, prev_dba.cycle_b));
    restore_result(dev.reg_write(fpp::REG_DBA_CBAC, prev_dba.cbac & !fpp::DBA_CBAC_SWOVR));
    restore_result(fpp::urx_ind_write(
        dev,
        fpp::URX_TCONT_MEM_ID,
        fpp::GPON_ALLOC_ID_SN.into(),
        prev_tcont_fe,
    ));
    for (addr, value) in restore {
        restore_result(dev.reg_write(addr, value));
    }
    restore_result(dev.reg_write(fpp::REG_GREG_XGPON_SEL, prev_xg));
    if dtx_restored {
        restore_result(dev.reg_write(fpp::REG_OPT_TX_DIS, prev_txdis));
    } else if arp.is_none() {
        restore_result(dev.reg_write(fpp::REG_DTX_TX_CFG, prev_dtx));
    }
    println!(
        "bringup: done assigned={} online={} cleanup_ok={}",
        state.assigned_ids.len(),
        state.online_ids.len(),
        cleanup_error.is_none()
    );
    if let Some(error) = cleanup_error {
        if let Err(active_error) = &result {
            eprintln!("bringup: active test failed: {active_error}");
        }
        eprintln!("bringup: cleanup incomplete: {error}");
        return Err(io::Error::other("bring-up cleanup incomplete"));
    }
    result
}

fn run_bringup_active(
    dev: &zx279201::Zx279201,
    Bringup {
        secs,
        max_onus,
        omcc_only,
        rxcfg_val,
        steady_probe,
        gem_test,
    }: Bringup,
    arp: Option<&gem_arp::Probe>,
    state: &mut BringupState,
    _prev_dtx: u32,
    _prev_txdis: u32,
    _prev_xg: u32,
) -> io::Result<()> {
    use openwrt_fttr::pon_engine::omci::wire::BaselineFrame;
    let checked = |result: io::Result<()>| if arp.is_some() { result } else { Ok(()) };

    // 1. Initialize native 1.244G PON SerDes + GPON MAC for the probed chip revision.
    let _ = fpp::init_gpon_mac_native(dev)?;
    let _ = rxcfg_val;
    checked(fpp::set_laser_enabled(dev, true))?;
    let pll = dev.reg_read(fpp::REG_PON_SERDES_PLL).unwrap_or(0);
    let rx = dev.reg_read(fpp::REG_PON_SERDES_RX).unwrap_or(0);
    println!("bringup: mac_native pll=0x{pll:08x} rx=0x{rx:08x} max_onus={max_onus}");

    let oh = fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD;
    let mut ext = [0u8; 10];
    ext[0] = fpp::GPON_EXT_BURST_PRE_RANGING;
    ext[1] = fpp::GPON_EXT_BURST_POST_RANGING;
    let sn_map = fpp::build_gpon_discovery_bwmap(fpp::GPON_ALLOC_ID_SN, true);

    let mut reg = state::OnuRegistry::new();
    let BringupState {
        online_ids,
        assigned_ids,
        saved_slot,
    } = state;
    let mut rx_drain_count = 0u32;

    // 2. Discover & activate ONUs to O5.
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut next_disc = Instant::now();
    let mut round = 0u32;
    let mut steady_committed = false;
    while Instant::now() < deadline {
        if Instant::now() >= next_disc {
            round += 1;
            checked(fpp::send_ploamd(dev, 0xff, 0x01, &oh, 3).map(|_| ()))?;
            checked(fpp::send_ploamd(dev, 0xff, 0x14, &ext, 3).map(|_| ()))?;
            checked(fpp::send_ploamd(dev, 0xff, 0x0c, &[0; 10], 3).map(|_| ()))?;
            if assigned_ids.len() < max_onus {
                let d_alloc0 = dev.reg_read(fpp::REG_UGTC_ALLOC_CNT).unwrap_or(0);
                let d_bwm0 = dev.reg_read(fpp::REG_DGTC_BWM_CNT).unwrap_or(0);
                let d_sup0 = dev.reg_read(fpp::REG_DTX_SUPERCNT).unwrap_or(0);
                checked(fpp::dba_commit_gpon_bwmap(dev, &sn_map, 4).map(|_| ()))?;
                thread::sleep(Duration::from_millis(5));
                if round == 1 {
                    println!(
                        "bringup: disc_r1 sup_d={} bwm_d={} alloc_d={}",
                        dev.reg_read(fpp::REG_DTX_SUPERCNT)
                            .unwrap_or(0)
                            .wrapping_sub(d_sup0),
                        dev.reg_read(fpp::REG_DGTC_BWM_CNT)
                            .unwrap_or(0)
                            .wrapping_sub(d_bwm0),
                        dev.reg_read(fpp::REG_UGTC_ALLOC_CNT)
                            .unwrap_or(0)
                            .wrapping_sub(d_alloc0),
                    );
                }
                // Drain SN responses.
                while Instant::now() < deadline {
                    let e = match fpp::poll_ploamu(dev) {
                        Ok(Some(e)) => e,
                        Err(e) if arp.is_some() => return Err(e),
                        _ => break,
                    };
                    if !e.is_sn_response || e.crc_error {
                        continue;
                    }
                    if assigned_ids.len() >= max_onus {
                        continue;
                    }
                    if let Some((vendor, serial)) = e.serial_number() {
                        if arp.is_some_and(|p| !p.targets(vendor, serial)) {
                            continue;
                        }
                        let slot = reg.discover(vendor, serial)?.clone();
                        if slot.state == openwrt_fttr::pon_engine::ploam::OnuState::O3SerialNumber
                            && !assigned_ids.contains(&slot.onu_id)
                        {
                            let assign = slot.assign_onu_id_frame();
                            let assign_pl = assign.payload;
                            if arp.is_some() {
                                let save = |tag: u16| -> io::Result<_> {
                                    Ok((
                                        tag,
                                        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, tag.into())?,
                                        fpp::ursm_ind_read(dev, 1, tag.into())?,
                                    ))
                                };
                                *saved_slot = Some([
                                    save(slot.omcc_gem)?,
                                    save(fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(slot.onu_id))?,
                                ]);
                            }
                            assigned_ids.push(slot.onu_id);
                            checked(
                                fpp::send_ploamd(
                                    dev,
                                    assign.onu_id,
                                    assign.message_id,
                                    &assign_pl,
                                    3,
                                )
                                .map(|_| ()),
                            )?;
                            checked(fpp::set_urx_tcont_entry(
                                dev,
                                u16::from(slot.onu_id),
                                slot.onu_id,
                                true,
                            ))?;
                            reg.mark_assigned(slot.onu_id, slot.epoch)?;
                            println!("bringup: O3->O4 onu={} epoch={}", slot.onu_id, slot.epoch);
                        }
                    }
                }
            }
            // Range any O4 ONUs.
            let pending_range: Vec<u8> = assigned_ids
                .iter()
                .copied()
                .filter(|id| !online_ids.contains(id))
                .collect();
            for onu_id in pending_range {
                let rng_map = fpp::build_gpon_discovery_bwmap(u16::from(onu_id), false);
                checked(fpp::dba_commit_gpon_bwmap(dev, &rng_map, 4).map(|_| ()))?;
                thread::sleep(Duration::from_millis(6));
                while Instant::now() < deadline {
                    let e = match fpp::poll_ploamu(dev) {
                        Ok(Some(e)) => e,
                        Err(e) if arp.is_some() => return Err(e),
                        _ => break,
                    };
                    if e.crc_error || !e.is_ranging || e.msg_id != 0x01 || e.onu_id != onu_id {
                        continue;
                    }
                    let Some(slot) = reg.get(onu_id).cloned() else {
                        continue;
                    };
                    if slot.state != openwrt_fttr::pon_engine::ploam::OnuState::O4Ranging {
                        continue;
                    }
                    if arp.is_some_and(|probe| {
                        !e.serial_number()
                            .is_some_and(|(vendor, serial)| probe.targets(vendor, serial))
                    }) {
                        continue;
                    }
                    let eqd = fpp::calc_eqd_bits(&e);
                    // 1. Extended_Burst_Length (0x14) + Ranging_Time (0x04).
                    checked(fpp::send_ploamd(dev, onu_id, 0x14, &ext, 3).map(|_| ()))?;
                    let delay = slot.assign_delay_frame(eqd);
                    let delay_pl = delay.payload;
                    checked(
                        fpp::send_ploamd(dev, delay.onu_id, delay.message_id, &delay_pl, 3)
                            .map(|_| ()),
                    )?;
                    // 2. Configure_Port-ID (0x0e): activate OMCC GEM = onu_id.
                    let mut cp_pl = [0u8; 10];
                    cp_pl[0] = 0x01;
                    cp_pl[1] = (slot.omcc_gem >> 4) as u8;
                    cp_pl[2] = ((slot.omcc_gem & 0x0f) << 4) as u8;
                    checked(fpp::send_ploamd(dev, onu_id, 0x0e, &cp_pl, 3).map(|_| ()))?;
                    // 3. Assign_Alloc-ID (0x0a): Data T-CONT = 0x100 + onu_id.
                    let alloc_id = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(onu_id);
                    let mut aa_pl = [0u8; 10];
                    aa_pl[0] = (alloc_id >> 4) as u8;
                    aa_pl[1] = ((alloc_id & 0x0f) << 4) as u8;
                    aa_pl[2] = 0x01;
                    checked(fpp::send_ploamd(dev, onu_id, 0x0a, &aa_pl, 3).map(|_| ()))?;
                    // 4. Configure GURX T-CONT & URSM GEM destinations.
                    checked(fpp::set_urx_tcont_entry(
                        dev,
                        u16::from(onu_id),
                        onu_id,
                        true,
                    ))?;
                    checked(fpp::set_urx_tcont_entry(dev, alloc_id, onu_id, true))?;
                    checked(fpp::set_gem_dest(
                        dev,
                        slot.omcc_gem,
                        fpp::URSM_DEST_OMCI_0701,
                    ))?;
                    checked(fpp::set_gem_dest(dev, alloc_id, fpp::URSM_DEST_ETH_0702))?;
                    reg.mark_ranged(onu_id, slot.epoch, eqd)?;
                    online_ids.push(onu_id);
                    steady_committed = false;
                    println!(
                        "bringup: ranging configured onu={} epoch={} eqd_bits={} exp=({},{}) act=({},{}) bs={} tcont=({:?},{:?},{:?}) ursm_omcc={:?} ursm_data={:?}",
                        onu_id,
                        slot.epoch,
                        eqd,
                        e.expected_frame,
                        e.expected_start,
                        e.actual_frame,
                        e.actual_start,
                        e.bit_shift,
                        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into()),
                        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, u32::from(onu_id)),
                        fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, u32::from(alloc_id)),
                        fpp::ursm_ind_read(dev, 1, u32::from(slot.omcc_gem)),
                        fpp::ursm_ind_read(dev, 1, u32::from(alloc_id)),
                    );
                }
            }
            // Commit steady-state map once all target/assigned ONUs are online.
            if !online_ids.is_empty() && online_ids.len() >= assigned_ids.len() && !steady_committed
            {
                let steady_list: Vec<(u8, bool)> =
                    online_ids.iter().map(|&id| (id, !omcc_only)).collect();
                let steady = fpp::build_gpon_steady_bwmap(&steady_list);
                println!(
                    "bringup: steady entries={} omcc_only={omcc_only} rxcfg=0x{rxcfg_val:04x}",
                    steady.len()
                );
                for (idx, &(w0, w1)) in steady.iter().enumerate() {
                    println!("  want[{idx}] = (0x{w0:08x}, 0x{w1:08x})");
                }
                if let Some(probe) = arp {
                    let target = fpp::dba_commit_gpon_bwmap(dev, &steady, 0)?;
                    fpp::dba_wait_switch_done(dev, Duration::from_millis(50))?;
                    if fpp::dba_map_state(dev)?.active_map() != target {
                        return Err(io::Error::other("steady BWmap did not become active"));
                    }
                    let slot = reg
                        .get(online_ids[0])
                        .ok_or_else(|| io::Error::other("no ranging slot"))?;
                    return probe.exchange(slot);
                }
                let sc = fpp::dba_commit_gpon_bwmap(dev, &steady, 0);
                let sw = fpp::dba_wait_switch_done(dev, Duration::from_millis(50));
                let st = fpp::dba_map_state(dev).unwrap_or_default();
                steady_committed = true;
                println!(
                    "bringup: steady commit={sc:?} sw={sw:?} cbac=0x{:08x} cbas=0x{:08x} cycA=0x{:08x} cycB=0x{:08x}",
                    st.cbac, st.cbas, st.cycle_a, st.cycle_b
                );
                if let Ok(target) = sc {
                    if fpp::dba_bwm_req(dev).is_ok()
                        && fpp::dba_bwm_ack(dev, Duration::from_millis(20)).is_ok()
                    {
                        for idx in 0..steady.len() {
                            let rb = fpp::dba_map_entry_read(dev, target, idx as u32);
                            println!(
                                "  readback bank={target}[{idx}] = {:?}",
                                rb.map(|(a, b)| (format!("0x{a:08x}"), format!("0x{b:08x}")))
                            );
                        }
                        let _ = fpp::dba_bwm_opt_done(dev);
                    }
                }
                if online_ids.len() >= max_onus || round >= 3 {
                    break;
                }
            }
            next_disc = Instant::now() + Duration::from_millis(250);
        }
        thread::sleep(Duration::from_millis(5));
    }

    if arp.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "selected ONU did not reach the steady grant",
        ));
    }

    // 3. Test real 0x0701 OMCI Get ME 256 (ONU-G) round-trip!
    if !online_ids.is_empty() && steady_probe {
        let onu_id = online_ids[0];
        let eqd_base = reg.get(onu_id).and_then(|s| s.eq_delay).unwrap_or(0);
        let snap_cnt = |dev: &zx279201::Zx279201| {
            (
                dev.reg_read(fpp::REG_DTX_SUPERCNT).unwrap_or(0),
                dev.reg_read(fpp::REG_DGTC_BWM_CNT).unwrap_or(0),
                dev.reg_read(fpp::REG_UGTC_ALLOC_CNT).unwrap_or(0),
                dev.reg_read(fpp::REG_UGTC_BSTSEOP_CNT).unwrap_or(0),
                dev.reg_read(fpp::REG_UGTC_PLOAM_CNT).unwrap_or(0),
                dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0),
                dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0),
                dev.reg_read(0x030270).unwrap_or(0),
                dev.reg_read(0x030282).unwrap_or(0),
                dev.reg_read(0x030232).unwrap_or(0),
            )
        };
        let m_s = vec![fpp::GponBwmapItem {
            first_of_burst: true,
            last_of_burst: true,
            end_of_frame: true,
            end_of_map: true,
            alloc_id: u16::from(onu_id),
            ploam_en: true,
            start_time: 1000,
            stop_time: 1255,
            ..fpp::GponBwmapItem::default()
        }
        .encode()];
        let _ = fpp::dba_commit_gpon_bwmap(dev, &m_s, 0);
        let _ = fpp::dba_wait_switch_done(dev, Duration::from_millis(50));

        let test_cfg = |label: &str, t3_r: u8, ponrst: u32, win: u32, del: u32, eqd_adj: i32| {
            let mut ext2 = [0u8; 10];
            ext2[0] = 0x28;
            ext2[1] = t3_r;
            let _ = fpp::send_ploamd(dev, onu_id, 0x14, &ext2, 3);
            let new_eqd = (eqd_base as i64 + i64::from(eqd_adj)).max(0) as u32;
            let mut d_pl = [0u8; 10];
            d_pl[1..5].copy_from_slice(&new_eqd.to_be_bytes());
            let _ = fpp::send_ploamd(dev, onu_id, 0x04, &d_pl, 3);
            let _ = dev.reg_write(fpp::REG_URX_WIN_CFG, win);
            let _ = dev.reg_write(fpp::REG_URX_PONRST, ponrst);
            let _ = dev.reg_write(fpp::REG_URX_DEL_CFG0, del);
            thread::sleep(Duration::from_millis(5));
            let c0 = snap_cnt(dev);
            thread::sleep(Duration::from_millis(40));
            let c1 = snap_cnt(dev);
            let mut ok_plm = 0u32;
            let mut err_plm = 0u32;
            let mut sample = String::new();
            while let Ok(Some(e)) = fpp::poll_ploamu(dev) {
                if e.crc_error {
                    err_plm += 1;
                } else {
                    ok_plm += 1;
                }
                if sample.is_empty() {
                    sample = format!(
                        "(o={},m=0x{:02x},e={},af={},ef={},as={},es={})",
                        e.onu_id,
                        e.msg_id,
                        u8::from(e.crc_error),
                        e.actual_frame,
                        e.expected_frame,
                        e.actual_start,
                        e.expected_start
                    );
                }
            }
            println!(
                "sprobe {label:20} alloc={:3} sop={:3} eop={:3} ok={:3} err={:3} bip={:4} sync={:3} dbru={:3} q=({ok_plm}/{err_plm}) {sample}",
                c1.2.wrapping_sub(c0.2),
                ((c1.3 >> 16) as u16).wrapping_sub((c0.3 >> 16) as u16),
                (c1.3 as u16).wrapping_sub(c0.3 as u16),
                c1.5.wrapping_sub(c0.5),
                c1.6.wrapping_sub(c0.6),
                c1.7.wrapping_sub(c0.7),
                c1.8.wrapping_sub(c0.8),
                c1.9.wrapping_sub(c0.9),
            );
        };
        // Sweep t3_ranged + lead + wincfg + delcfg (1-bit err) + eqd_adj!
        test_cfg(
            "t3=20,l=22,d0",
            0x20,
            0x9022_8300,
            0x2f29_ffff,
            0x0fab_5983,
            0,
        );
        test_cfg(
            "t3=20,l=22,d1",
            0x20,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=20,l=22,d2",
            0x20,
            0x9022_8300,
            0x2f29_ffff,
            0x4fab_5983,
            0,
        );
        test_cfg(
            "t3=28,l=22,d1",
            0x28,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=40,l=22,d1",
            0x40,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=60,l=22,d1",
            0x60,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=60,l=40,d1",
            0x60,
            0x9040_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=60,l=40,d1,w30",
            0x60,
            0x9040_8300,
            0x301d_211d,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=40,l=18,d1",
            0x40,
            0x9018_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=40,l=10,d1",
            0x40,
            0x9010_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=40,l=22,d1,a-8",
            0x40,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            -8,
        );
        test_cfg(
            "t3=40,l=22,d1,a+8",
            0x40,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            8,
        );
        test_cfg(
            "t3=40,l=22,d1,a+32",
            0x40,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            32,
        );
        test_cfg(
            "t3=40,l=22,d1,a-32",
            0x40,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            -32,
        );
        test_cfg(
            "t3=40,l=22,d1,a+128",
            0x40,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            128,
        );
        test_cfg(
            "t3=40,l=22,d1,a-128",
            0x40,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            -128,
        );
        test_cfg(
            "t3=40,l=40,d1,cold",
            0x40,
            0xa640_9939,
            0x301d_211d,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=60,l=40,d1,cold",
            0x60,
            0xa640_9939,
            0x301d_211d,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "t3=60,l=40,d2,cold",
            0x60,
            0xa640_9939,
            0x301d_211d,
            0x4fab_5983,
            0,
        );
        // Also try with rxcfg=0x10ee!
        let _ = dev.reg_write(fpp::REG_URX_RXCFG, 0x10ee);
        test_cfg(
            "rx10,t3=60,l=40,d1",
            0x60,
            0x9040_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        test_cfg(
            "rx10,t3=40,l=22,d1",
            0x40,
            0x9022_8300,
            0x2f29_ffff,
            0x2fab_5983,
            0,
        );
        let _ = dev.reg_write(fpp::REG_URX_RXCFG, rxcfg_val);
        // Also try OH with t3=0x40 and extended burst!
        let _ = dev.reg_write(fpp::REG_URX_TRDIS, 2);
    } else if !online_ids.is_empty() {
        let stats0 = dev.stats().unwrap();
        let sup0 = dev.reg_read(fpp::REG_DTX_SUPERCNT).unwrap_or(0);
        let bwm0 = dev.reg_read(fpp::REG_DGTC_BWM_CNT).unwrap_or(0);
        let alloc0 = dev.reg_read(fpp::REG_UGTC_ALLOC_CNT).unwrap_or(0);
        let bst0 = dev.reg_read(fpp::REG_UGTC_BSTSEOP_CNT).unwrap_or(0);
        let u_plm0 = dev.reg_read(fpp::REG_UGTC_PLOAM_CNT).unwrap_or(0);
        let gem0 = dev.reg_read(0x0302c5).unwrap_or(0);
        let pay0 = dev.reg_read(0x0302c6).unwrap_or(0);
        let bip0 = dev.reg_read(0x030270).unwrap_or(0);
        let nomsg0 = dev.reg_read(fpp::REG_NO_MESSAGE_CNT).unwrap_or(0);
        let plm_ok0 = dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0);
        let plm_err0 = dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0);
        let mopc_cnt0 = dev.reg_read(0x040311).unwrap_or(0);
        let dbru0 = dev.reg_read(0x030232).unwrap_or(0);
        let mut tid = 0x8001u16;
        let mut ploamu_seen = 0u32;
        thread::sleep(Duration::from_millis(100));
        while let Ok(Some(e)) = fpp::poll_ploamu(dev) {
            ploamu_seen += 1;
            if ploamu_seen <= 8 {
                println!(
                    "bringup: steady ploamu onu={} msg=0x{:02x} crc_err={} sn={} rng={} bs={} exp=({},{}) act=({},{})",
                    e.onu_id, e.msg_id, e.crc_error, e.is_sn_response, e.is_ranging,
                    e.bit_shift, e.expected_frame, e.expected_start, e.actual_frame, e.actual_start
                );
            }
        }
        let st_mid = fpp::dba_map_state(dev).unwrap_or_default();
        let bwm_mid = dev.reg_read(0x030a81).unwrap_or(0);
        let bst_mid = dev.reg_read(fpp::REG_UGTC_BSTSEOP_CNT).unwrap_or(0);
        println!(
            "bringup: pre_omci ploamu_seen={ploamu_seen} cbas=0x{:08x} cbac=0x{:08x} bwmrd=0x{bwm_mid:08x} sup_d={} bwm_d={} alloc_d={} sop_d={} eop_d={} uplm_d={} nomsg_d={} bip_d={} plm_ok_d={} plm_err_d={} dbru_d={} rxsts=0x{:08x} urc_sync=0x{:08x} urc_ed=0x{:08x} trdis={} dtx=0x{:08x} txdis=0x{:08x} pll=0x{:08x} rx=0x{:08x}",
            st_mid.cbas,
            st_mid.cbac,
            dev.reg_read(fpp::REG_DTX_SUPERCNT)
                .unwrap_or(0)
                .wrapping_sub(sup0),
            dev.reg_read(fpp::REG_DGTC_BWM_CNT)
                .unwrap_or(0)
                .wrapping_sub(bwm0),
            dev.reg_read(fpp::REG_UGTC_ALLOC_CNT)
                .unwrap_or(0)
                .wrapping_sub(alloc0),
            ((bst_mid >> 16) as u16).wrapping_sub((bst0 >> 16) as u16),
            (bst_mid as u16).wrapping_sub(bst0 as u16),
            dev.reg_read(fpp::REG_UGTC_PLOAM_CNT)
                .unwrap_or(0)
                .wrapping_sub(u_plm0),
            dev.reg_read(fpp::REG_NO_MESSAGE_CNT)
                .unwrap_or(0)
                .wrapping_sub(nomsg0),
            dev.reg_read(0x030270).unwrap_or(0).wrapping_sub(bip0),
            dev.reg_read(fpp::REG_PLM_CRC_OK_CNT)
                .unwrap_or(0)
                .wrapping_sub(plm_ok0),
            dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT)
                .unwrap_or(0)
                .wrapping_sub(plm_err0),
            dev.reg_read(0x030232).unwrap_or(0).wrapping_sub(dbru0),
            dev.reg_read(fpp::REG_URX_RXSTS).unwrap_or(0),
            dev.reg_read(0x030282).unwrap_or(0),
            dev.reg_read(0x030283).unwrap_or(0),
            dev.reg_read(fpp::REG_URX_TRDIS).unwrap_or(0),
            dev.reg_read(fpp::REG_DTX_TX_CFG).unwrap_or(0),
            dev.reg_read(fpp::REG_OPT_TX_DIS).unwrap_or(0),
            dev.reg_read(fpp::REG_PON_SERDES_PLL).unwrap_or(0),
            dev.reg_read(fpp::REG_PON_SERDES_RX).unwrap_or(0),
        );
        for &onu_id in online_ids.iter() {
            // ME 256 (ONU-G), MT=0x49 (AR=1 | Get), attr mask 0xe000 (VendorId, Version, SN).
            let mut body = [0u8; 32];
            body[0] = 0xe0;
            body[1] = 0x00;
            let frame = BaselineFrame::new(tid, 0x49, 256, 0, body);
            tid += 1;
            let full_bytes = frame.to_bytes();
            let mut hw_pdu = [0u8; fpp::OMCI_HW_CRC_PDU_LEN];
            hw_pdu.copy_from_slice(&full_bytes[..fpp::OMCI_HW_CRC_PDU_LEN]);
            hw_pdu[40..44].copy_from_slice(&0x0000_0028u32.to_be_bytes());
            let wire = fpp::encode_omci_eth_frame(&hw_pdu);
            let tx_res = dev.tx_frame(zx279201::TPID_OMCI, u16::from(onu_id), &wire);
            println!(
                "bringup: OMCI TX Get ME 256 onu={onu_id} tid=0x{:04x} res={tx_res:?}",
                tid - 1
            );
            let rx_deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < rx_deadline {
                while let Ok(Some(e)) = fpp::poll_ploamu(dev) {
                    ploamu_seen += 1;
                    if ploamu_seen <= 12 {
                        println!(
                            "bringup: omci_wait ploamu onu={} msg=0x{:02x} crc_err={} bs={} exp=({},{}) act=({},{})",
                            e.onu_id, e.msg_id, e.crc_error, e.bit_shift,
                            e.expected_frame, e.expected_start, e.actual_frame, e.actual_start
                        );
                    }
                }
                match dev.rx_frame() {
                    Ok(Some((tpid, tag, data))) => {
                        rx_drain_count += 1;
                        let pdu_len = data.len().saturating_sub(fpp::OMCI_CPU_HDR_LEN);
                        let hdr_tpid = if data.len() >= 16 {
                            u16::from_be_bytes([data[12], data[13]])
                        } else {
                            0
                        };
                        let hdr_tag = if data.len() >= 16 {
                            u16::from_be_bytes([data[14], data[15]])
                        } else {
                            0
                        };
                        let mut decoded = String::from("raw");
                        if tpid == zx279201::TPID_OMCI && pdu_len >= fpp::OMCI_HW_CRC_PDU_LEN {
                            let pdu = &data[fpp::OMCI_CPU_HDR_LEN..];
                            let f_tid = u16::from_be_bytes([pdu[0], pdu[1]]);
                            let f_mt = pdu[2];
                            let f_cls = u16::from_be_bytes([pdu[4], pdu[5]]);
                            let f_inst = u16::from_be_bytes([pdu[6], pdu[7]]);
                            let f_rc = pdu[8];
                            let sw_crc_ok = if pdu.len() >= 48 {
                                BaselineFrame::from_bytes(pdu).is_ok()
                            } else {
                                false
                            };
                            decoded = format!(
                                "tid=0x{f_tid:04x} mt=0x{f_mt:02x} me={f_cls}/{f_inst} rc={f_rc} sw_crc={sw_crc_ok}"
                            );
                        }
                        println!(
                            "bringup: RX tpid=0x{tpid:04x} tag={tag} wire_len={} pdu_len={pdu_len} hdr_tpid=0x{hdr_tpid:04x} hdr_tag={hdr_tag} {decoded}",
                            data.len()
                        );
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(2)),
                    Err(e) => {
                        eprintln!("bringup: rx error: {e}");
                        break;
                    }
                }
            }
        }
        let stats1 = dev.stats().unwrap();
        let sup1 = dev.reg_read(fpp::REG_DTX_SUPERCNT).unwrap_or(0);
        let bwm1 = dev.reg_read(fpp::REG_DGTC_BWM_CNT).unwrap_or(0);
        let gem1 = dev.reg_read(0x0302c5).unwrap_or(0);
        let pay1 = dev.reg_read(0x0302c6).unwrap_or(0);
        let bip1 = dev.reg_read(0x030270).unwrap_or(0);
        let plm_ok1 = dev.reg_read(fpp::REG_PLM_CRC_OK_CNT).unwrap_or(0);
        let plm_err1 = dev.reg_read(fpp::REG_PLM_CRC_ERR_CNT).unwrap_or(0);
        let alloc1 = dev.reg_read(fpp::REG_UGTC_ALLOC_CNT).unwrap_or(0);
        let bst1 = dev.reg_read(fpp::REG_UGTC_BSTSEOP_CNT).unwrap_or(0);
        let u_plm1 = dev.reg_read(fpp::REG_UGTC_PLOAM_CNT).unwrap_or(0);
        let nomsg1 = dev.reg_read(fpp::REG_NO_MESSAGE_CNT).unwrap_or(0);
        let mopc_cnt1 = dev.reg_read(0x040311).unwrap_or(0);
        println!(
            "bringup: stats tx={}->{} rx={}->{} drops={}->{} tx_err={}->{} drained={rx_drain_count} sup_d={} bwm_d={} alloc_d={} sop_d={} eop_d={} uplm_d={} nomsg_d={} gem_d={} pay_d={} bip_d={} plm_ok_d={} plm_err_d={} mopc_d={} rsm=0x{:08x} mopc={}",
            stats0.tx_frames,
            stats1.tx_frames,
            stats0.rx_frames,
            stats1.rx_frames,
            stats0.rx_drops,
            stats1.rx_drops,
            stats0.tx_errors,
            stats1.tx_errors,
            sup1.wrapping_sub(sup0),
            bwm1.wrapping_sub(bwm0),
            alloc1.wrapping_sub(alloc0),
            ((bst1 >> 16) as u16).wrapping_sub((bst0 >> 16) as u16),
            (bst1 as u16).wrapping_sub(bst0 as u16),
            u_plm1.wrapping_sub(u_plm0),
            nomsg1.wrapping_sub(nomsg0),
            gem1.wrapping_sub(gem0),
            pay1.wrapping_sub(pay0),
            bip1.wrapping_sub(bip0),
            plm_ok1.wrapping_sub(plm_ok0),
            plm_err1.wrapping_sub(plm_err0),
            mopc_cnt1.wrapping_sub(mopc_cnt0),
            dev.reg_read(fpp::REG_RSMCON_0_G_FPP).unwrap_or(0),
            dev.reg_read(fpp::REG_MOPC_EN).unwrap_or(0),
        );
        println!(
            "bringup: tpid omci=0x{:08x} eth=0x{:08x} dah=0x{:08x} dal=0x{:08x} sal=0x{:08x}",
            dev.reg_read(fpp::REG_OMCI_CFG_TPID).unwrap_or(0),
            dev.reg_read(fpp::REG_ETH_CFG_TPID).unwrap_or(0),
            dev.reg_read(fpp::REG_OMCI_CFG_DAH).unwrap_or(0),
            dev.reg_read(fpp::REG_OMCI_CFG_DAL).unwrap_or(0),
            dev.reg_read(fpp::REG_OMCI_CFG_SAL).unwrap_or(0),
        );
        if gem_test {
            let mut gtid = 0x9001u16;
            let mut provisioned: Vec<(u8, u16)> = Vec::new();
            for &onu_id in online_ids.iter() {
                let alloc_id = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(onu_id);
                // 1. MIB Reset (0x4f) on ME 2/0.
                let rst = omci_req_wait(dev, onu_id, &mut gtid, 0x4f, 2, 0, [0; 32], 3000);
                println!(
                    "gem: onu={onu_id} MIB_RESET rc={:?}",
                    rst.map(|r| (r.4[0], r.5))
                );
                // 2. MIB Upload (0x4d) -> count of commands.
                let up = omci_req_wait(dev, onu_id, &mut gtid, 0x4d, 2, 0, [0; 32], 3000);
                let total = up
                    .map(|r| u16::from_be_bytes([r.4[0], r.4[1]]))
                    .unwrap_or(0);
                let mut unis = Vec::new();
                let mut veip: Option<u16> = None;
                let mut tcont: Option<u16> = None;
                let mut us_q: Option<u16> = None;
                let mut ds_q: Option<u16> = None;
                for seq in 0..total.min(512) {
                    let mut b = [0u8; 32];
                    b[0..2].copy_from_slice(&seq.to_be_bytes());
                    if let Some((_, 0x2e, 2, 0, r, _)) =
                        omci_req_wait(dev, onu_id, &mut gtid, 0x4e, 2, 0, b, 500)
                    {
                        let cls = u16::from_be_bytes([r[0], r[1]]);
                        let inst = u16::from_be_bytes([r[2], r[3]]);
                        match cls {
                            11 if unis.len() < 4 => unis.push(inst),
                            329 if veip.is_none() => veip = Some(inst),
                            262 if tcont.is_none() => tcont = Some(inst),
                            277 => {
                                if inst >= 0x8000 && us_q.is_none() {
                                    us_q = Some(inst);
                                } else if inst < 0x8000 && ds_q.is_none() {
                                    ds_q = Some(inst);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                println!(
                    "gem: onu={onu_id} mib_cmds={total} unis={unis:?} veip={veip:?} tcont={tcont:?} us_q={us_q:?} ds_q={ds_q:?}"
                );
                let (Some(tc), Some(uq), Some(dq)) = (tcont, us_q, ds_q) else {
                    println!("gem: onu={onu_id} missing tcont/queue, skip provisioning");
                    continue;
                };
                // 3. Minimal G.988 bridge provisioning.
                let mut c = [0u8; 32];
                // Create ME 45 (MAC bridge 1)
                c[0] = 1;
                c[1] = 1;
                c[2] = 1;
                c[3..5].copy_from_slice(&0xffffu16.to_be_bytes());
                c[5..7].copy_from_slice(&(15u16 * 256).to_be_bytes());
                c[7..9].copy_from_slice(&(5u16 * 256).to_be_bytes());
                c[9..11].copy_from_slice(&(15u16 * 256).to_be_bytes());
                c[15..17].copy_from_slice(&300u16.to_be_bytes());
                let r45 = omci_req_wait(dev, onu_id, &mut gtid, 0x44, 45, 1, c, 1000);
                // Unlock & bridge UNIs
                for (idx, &uni) in unis.iter().enumerate() {
                    let mut bp = [0u8; 32];
                    bp[0..2].copy_from_slice(&1u16.to_be_bytes());
                    bp[2] = (idx + 1) as u8;
                    bp[3] = 1;
                    bp[4..6].copy_from_slice(&uni.to_be_bytes());
                    bp[8..10].copy_from_slice(&1u16.to_be_bytes());
                    bp[10] = 1;
                    let _ = omci_req_wait(
                        dev,
                        onu_id,
                        &mut gtid,
                        0x44,
                        47,
                        0x2101 + idx as u16,
                        bp,
                        1000,
                    );
                    let mut un = [0u8; 32];
                    un[0] = 0x08;
                    let _ = omci_req_wait(dev, onu_id, &mut gtid, 0x48, 11, uni, un, 1000);
                }
                if let Some(vi) = veip {
                    let mut bp = [0u8; 32];
                    bp[0..2].copy_from_slice(&1u16.to_be_bytes());
                    bp[2] = 0x20;
                    bp[3] = 11;
                    bp[4..6].copy_from_slice(&vi.to_be_bytes());
                    bp[8..10].copy_from_slice(&1u16.to_be_bytes());
                    bp[10] = 1;
                    let _ = omci_req_wait(dev, onu_id, &mut gtid, 0x44, 47, 0xa101, bp, 1000);
                    let mut un = [0u8; 32];
                    un[0] = 0x80;
                    let _ = omci_req_wait(dev, onu_id, &mut gtid, 0x48, 329, vi, un, 1000);
                }
                // Set ME 262 (T-CONT -> alloc_id)
                let mut tcb = [0u8; 32];
                tcb[0] = 0x80;
                tcb[2..4].copy_from_slice(&alloc_id.to_be_bytes());
                let r262 = omci_req_wait(dev, onu_id, &mut gtid, 0x48, 262, tc, tcb, 1000);
                // Create ME 272 (GAL eth profile 1)
                let mut g272 = [0u8; 32];
                g272[0..2].copy_from_slice(&1600u16.to_be_bytes());
                let r272 = omci_req_wait(dev, onu_id, &mut gtid, 0x44, 272, 1, g272, 1000);
                // Create ME 268 (GEM CTP = alloc_id, bidir)
                let mut g268 = [0u8; 32];
                g268[0..2].copy_from_slice(&alloc_id.to_be_bytes());
                g268[2..4].copy_from_slice(&tc.to_be_bytes());
                g268[4] = 3;
                g268[5..7].copy_from_slice(&uq.to_be_bytes());
                g268[9..11].copy_from_slice(&dq.to_be_bytes());
                let r268 = omci_req_wait(dev, onu_id, &mut gtid, 0x44, 268, alloc_id, g268, 1000);
                // Create ME 266 (GEM IW TP = alloc_id -> bridge 1)
                let mut g266 = [0u8; 32];
                g266[0..2].copy_from_slice(&alloc_id.to_be_bytes());
                g266[2] = 1;
                g266[3..5].copy_from_slice(&1u16.to_be_bytes());
                g266[7..9].copy_from_slice(&1u16.to_be_bytes());
                let r266 = omci_req_wait(dev, onu_id, &mut gtid, 0x44, 266, alloc_id, g266, 1000);
                // Create ME 47 (ANI bridge port -> alloc_id)
                let mut bp = [0u8; 32];
                bp[0..2].copy_from_slice(&1u16.to_be_bytes());
                bp[2] = 0x40;
                bp[3] = 5;
                bp[4..6].copy_from_slice(&alloc_id.to_be_bytes());
                bp[8..10].copy_from_slice(&1u16.to_be_bytes());
                bp[10] = 1;
                let r47 = omci_req_wait(dev, onu_id, &mut gtid, 0x44, 47, 0x0101, bp, 1000);
                // Shared broadcast/multicast GEMs 0x0ffe / 0x0ffd
                for (si, &sg) in [0x0ffeu16, 0x0ffdu16].iter().enumerate() {
                    let mut sg268 = [0u8; 32];
                    sg268[0..2].copy_from_slice(&sg.to_be_bytes());
                    sg268[4] = 2;
                    sg268[9..11].copy_from_slice(&dq.to_be_bytes());
                    let _ = omci_req_wait(dev, onu_id, &mut gtid, 0x44, 268, sg, sg268, 1000);
                    let mut sg281 = [0u8; 32];
                    sg281[0..2].copy_from_slice(&sg.to_be_bytes());
                    sg281[2] = 1;
                    sg281[3..5].copy_from_slice(&1u16.to_be_bytes());
                    sg281[7..9].copy_from_slice(&1u16.to_be_bytes());
                    let _ = omci_req_wait(dev, onu_id, &mut gtid, 0x44, 281, sg, sg281, 1000);
                    let mut sbp = [0u8; 32];
                    sbp[0..2].copy_from_slice(&1u16.to_be_bytes());
                    sbp[2] = 0x41 + si as u8;
                    sbp[3] = 6;
                    sbp[4..6].copy_from_slice(&sg.to_be_bytes());
                    sbp[8..10].copy_from_slice(&1u16.to_be_bytes());
                    sbp[10] = 1;
                    let _ = omci_req_wait(
                        dev,
                        onu_id,
                        &mut gtid,
                        0x44,
                        47,
                        0x0102 + si as u16,
                        sbp,
                        1000,
                    );
                }
                println!(
                    "gem: onu={onu_id} prov rc 45={:?} 262={:?} 272={:?} 268={:?} 266={:?} 47={:?}",
                    r45.map(|r| r.4[0]),
                    r262.map(|r| r.4[0]),
                    r272.map(|r| r.4[0]),
                    r268.map(|r| r.4[0]),
                    r266.map(|r| r.4[0]),
                    r47.map(|r| r.4[0]),
                );
                provisioned.push((onu_id, alloc_id));
            }
            // Send a real broadcast ARP request on TPID_ETH (0x0702) and watch for 0x0702 RX!
            if !provisioned.is_empty() {
                let mut arp = vec![0u8; 60];
                arp[0..6].copy_from_slice(&[0xff; 6]); // dst bcast
                arp[6..12].copy_from_slice(&[0x02, 0x00, 0x5a, 0x54, 0x45, 0x00]); // src
                arp[12..14].copy_from_slice(&0x0806u16.to_be_bytes()); // ARP
                arp[14..16].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
                arp[16..18].copy_from_slice(&0x0800u16.to_be_bytes()); // IPv4
                arp[18] = 6;
                arp[19] = 4;
                arp[20..22].copy_from_slice(&1u16.to_be_bytes()); // Request
                arp[22..28].copy_from_slice(&[0x02, 0x00, 0x5a, 0x54, 0x45, 0x00]);
                arp[28..32].copy_from_slice(&[192, 168, 1, 1]);
                arp[38..42].copy_from_slice(&[192, 168, 1, 2]);
                let s0 = dev.stats().unwrap();
                let gem0 = dev.reg_read(0x0302c5).unwrap_or(0);
                let pay0 = dev.reg_read(0x0302c6).unwrap_or(0);
                for &(onu_id, alloc_id) in &provisioned {
                    let r_u = dev.tx_frame(zx279201::TPID_ETH, alloc_id, &arp);
                    let r_b = dev.tx_frame(zx279201::TPID_ETH, 0x0ffe, &arp);
                    println!("gem: TX 0x0702 ARP onu={onu_id} alloc=0x{alloc_id:04x} uc={r_u:?} bc={r_b:?}");
                }
                let mut eth_rx = 0u32;
                let mut omci_rx = 0u32;
                let dl = Instant::now() + Duration::from_secs(6);
                let mut next_ping = Instant::now() + Duration::from_secs(2);
                while Instant::now() < dl {
                    if Instant::now() >= next_ping {
                        for &(_, alloc_id) in &provisioned {
                            let _ = dev.tx_frame(zx279201::TPID_ETH, alloc_id, &arp);
                        }
                        let _ = dev.tx_frame(zx279201::TPID_ETH, 0x0ffe, &arp);
                        next_ping = Instant::now() + Duration::from_secs(2);
                    }
                    match dev.rx_frame() {
                        Ok(Some((tpid, tag, data))) => {
                            if tpid == zx279201::TPID_ETH {
                                eth_rx += 1;
                                if eth_rx <= 32 {
                                    let etype = if data.len() >= 18 {
                                        u16::from_be_bytes([data[16], data[17]])
                                    } else {
                                        0
                                    };
                                    let dst = if data.len() >= 6 {
                                        format!(
                                            "{:02x}:{:02x}:{:02x}:xx:xx:{:02x}",
                                            data[0], data[1], data[2], data[5]
                                        )
                                    } else {
                                        String::new()
                                    };
                                    let src = if data.len() >= 12 {
                                        format!(
                                            "{:02x}:{:02x}:{:02x}:xx:xx:{:02x}",
                                            data[6], data[7], data[8], data[11]
                                        )
                                    } else {
                                        String::new()
                                    };
                                    println!(
                                        "gem: RX 0x0702 tag=0x{tag:04x} len={} etype=0x{etype:04x} dst={dst} src={src}",
                                        data.len()
                                    );
                                }
                            } else {
                                omci_rx += 1;
                            }
                        }
                        Ok(None) => thread::sleep(Duration::from_millis(2)),
                        Err(_) => break,
                    }
                }
                let s1 = dev.stats().unwrap();
                println!(
                    "gem: summary eth_rx={eth_rx} omci_rx={omci_rx} tx={}->{} rx={}->{} drops={}->{} gem_d={} pay_d={}",
                    s0.tx_frames,
                    s1.tx_frames,
                    s0.rx_frames,
                    s1.rx_frames,
                    s0.rx_drops,
                    s1.rx_drops,
                    dev.reg_read(0x0302c5).unwrap_or(0).wrapping_sub(gem0),
                    dev.reg_read(0x0302c6).unwrap_or(0).wrapping_sub(pay0),
                );
            }
        }
    }

    Ok(())
}
