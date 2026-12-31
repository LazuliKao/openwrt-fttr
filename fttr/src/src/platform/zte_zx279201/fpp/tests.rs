// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

use super::{
    bus::{
        encode_dba_bwmcmd, encode_ursm_ind_cmd, pack_ploamd, ploamd_trigger,
        send_ploamd_transaction, ursm_gemport_addr, PloamuEntry,
    },
    bwmap::{
        build_gpon_discovery_bwmap, dba_init_idle_maps_with, encode_gpon_bwmap_item, DbaMapState,
        GponBwmapItem,
    },
    mac::{decode_omci_eth_frame, encode_omci_eth_frame, DtxTxCfg},
    regs::*,
};
use std::{cell::Cell, io, time::Duration};

#[test]
fn dtx_tx_cfg_decodes_live_safe_value() {
    let cfg = DtxTxCfg(0x0000_0005);
    assert!(cfg.pondis_soft());
    assert!(!cfg.tx_enabled());
    assert!(cfg.scrambler_enabled());
    assert!(!cfg.fec_enabled());
    assert!(!cfg.aes_enabled());
}

#[test]
fn ploamd_packs_big_endian_words() {
    let payload = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a];
    let [d0, d1, d2] = pack_ploamd(0x07, 0x0e, &payload);
    assert_eq!(d0, 0x070e_0102);
    assert_eq!(d1, 0x0304_0506);
    assert_eq!(d2, 0x0708_090a);
}

#[test]
fn ploamd_rechecks_busy_and_returns_only_after_completion() {
    let run = |statuses: &[u32]| {
        let mut statuses = statuses.iter().copied();
        let reads = Cell::new(0);
        let mut writes = Vec::new();
        let result = send_ploamd_transaction(
            |reg| {
                assert_eq!(reg, REG_PLOAMD_CTRL);
                reads.set(reads.get() + 1);
                Ok(statuses.next().expect("unexpected status read"))
            },
            |reg, word| {
                writes.push((reads.get(), reg, word));
                Ok(())
            },
            [1, 2, 3],
            ploamd_trigger(3).unwrap(),
        );
        (result, writes)
    };
    let data_writes = [
        (1, REG_PLOAMD_DATA0, 1),
        (1, REG_PLOAMD_DATA1, 2),
        (1, REG_PLOAMD_DATA2, 3),
    ];
    let (result, writes) = run(&[1]);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert!(writes.is_empty());

    let (result, writes) = run(&[0, 1]);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert_eq!(writes, data_writes);

    let (result, writes) = run(&[0, 0, 7, 6]);
    assert_eq!(result.unwrap(), 6);
    assert_eq!(writes[..3], data_writes);
    assert_eq!(writes[3..], [(2, REG_PLOAMD_CTRL, 7)]);
    assert!(ploamd_trigger(0).is_err());
    assert!(ploamd_trigger(4).is_err());
}

#[test]
fn indirect_cmd_encoders_match_bit_layouts() {
    assert_eq!(encode_dba_bwmcmd(true, 0x05, 0x123), 0x1050_0123);
    assert_eq!(encode_dba_bwmcmd(false, 0x05, 0x123), 0x0050_0123);
    assert_eq!(encode_ursm_ind_cmd(true, 0x12, 0x045), 0x2120_0045);
    assert_eq!(encode_ursm_ind_cmd(false, 0x12, 0x045), 0x0120_0045);
}

#[test]
fn dba_and_ursm_table_helpers_match_g_fpp_metadata() {
    assert_eq!(DBA_CBAC_SWOVR, 1 << 8);
    assert_eq!(DBA_CBAC_CBARDY_G, 1 << 16);
    assert_eq!(DBA_CBAC_RW_MASK, DBA_CBAC_CBAE | DBA_CBAC_SWOVR);
    assert_eq!(REG_DBA_PLO_BYTE_G, 0x0003_0ad4);
    assert_eq!(REG_DBA_PLO_BYTE_G2, 0x0003_0adc);
    assert_eq!(DBA_CPU_CTRL_REQ_BWM, 1 << 1);
    assert_eq!(DBA_CPU_CTRL_TBL_REQ, 1 << 2);
    assert_eq!(DBA_CHS_CH_SEL, 1 << 0);

    let state = DbaMapState {
        cbac: DBA_CBAC_CBARDY_G | DBA_CBAC_SWOVR,
        cbas: DBA_CBAS_ACTMAP,
        cycle_a: 0,
        cycle_b: 0,
    };
    assert_eq!(state.active_map(), 1);
    assert_eq!(state.inactive_map(), 0);
    assert!(state.switch_pending());

    assert_eq!(ursm_gemport_addr(0x0100), 0x0010_0100);
    assert_eq!(ursm_gemport_addr(0x07ff), 0x0010_07ff);
    assert_eq!(ursm_gemport_addr(0x0800), 0x0110_0800);
}

#[test]
fn ploamu_entry_decodes_sn_response_and_timing() {
    let entry = PloamuEntry::decode([
        0xff01_5445,
        0x5354_1122,
        0x3344_0000,
        0xaa_ff_00_00 | (3 << 13) | (1 << 10) | (2 << 4) | 1,
        (0x0100 << 16) | 0x0142,
        0x0000_0007,
    ]);
    assert_eq!(entry.onu_id, 0xff);
    assert_eq!(entry.msg_id, 0x01);
    assert_eq!(entry.crc, 0xaa);
    assert_eq!(entry.bit_shift, 3);
    assert!(entry.is_sn_response);
    assert!(!entry.crc_error);
    assert!(!entry.is_ranging);
    assert_eq!(entry.actual_frame, 2);
    assert_eq!(entry.expected_frame, 1);
    assert_eq!(entry.expected_start, 0x0100);
    assert_eq!(entry.actual_start, 0x0142);
    assert_eq!(entry.vendor_ind, 0x07);
    assert_eq!(
        entry.serial_number(),
        Some((*b"TEST", [0x11, 0x22, 0x33, 0x44]))
    );
}

#[test]
fn gpon_bwmap_item_matches_hardware_metadata_and_cold_boot() {
    assert_eq!(DBA_MAPA_GPON_MEM_ID, 0);
    assert_eq!(DBA_MAPB_GPON_MEM_ID, 1);
    assert_eq!(
        GponBwmapItem::idle_end().encode(),
        (0x2300_0000, 0x0000_0000)
    );

    let (w0, w1) = encode_gpon_bwmap_item(0x0fe, 0x3779, 0x3785, true, false, false, 1);
    assert_eq!((w0 >> 31) & 1, 1);
    assert_eq!((w0 >> 30) & 1, 1);
    assert_eq!((w0 >> 12) & 0x0fff, 0x0fe);
    assert_eq!((w0 >> 10) & 1, 1);
    assert_eq!(w0 & 0x3, 1);
    assert_eq!(w1 >> 16, 0x3779);
    assert_eq!(w1 & 0xffff, 0x3785);

    let sn_map = build_gpon_discovery_bwmap(GPON_ALLOC_ID_SN, true);
    assert_eq!(sn_map.len(), 4);
    assert_eq!((sn_map[2].0 >> 28) & 1, 1);
    assert_eq!((sn_map[3].0 >> 25) & 3, 3);
}

#[test]
fn omci_cpu_frame_uses_hardware_crc_layout() {
    let payload = [0xaa; 44];
    let wire = encode_omci_eth_frame(&payload);
    assert_eq!(&wire[0..6], &OMCI_CPU_DA);
    assert_eq!(&wire[6..12], &OMCI_CPU_SA);
    assert_eq!(&wire[12..14], &OMCI_CPU_TYPE);
    assert_eq!(wire.len(), 104);
    assert_eq!(&wire[60..], &payload);

    let mut rx = [0; 108];
    rx[12..18].copy_from_slice(&[0x07, 0x01, 0x00, 0x03, 0x08, 0x00]);
    rx[64..].copy_from_slice(&payload);
    assert_eq!(decode_omci_eth_frame(3, &rx), Some(payload.as_slice()));
    assert_eq!(decode_omci_eth_frame(4, &rx), None);
    assert_eq!(decode_omci_eth_frame(3, &rx[..64]), None);
    assert_eq!(decode_omci_eth_frame(3, &rx[..107]), Some(&payload[..43]));
}

#[test]
fn dba_init_idle_maps_clears_stale_cbae_and_enforces_cbardy_g() {
    let idle = GponBwmapItem::idle_end().encode();

    // Ready case: clears CBAE first, writes both idle banks, sets only RW CBAE bit (not RO CBARDY_G).
    let mut ops = Vec::new();
    let mut idle_banks = Vec::new();
    dba_init_idle_maps_with(
        |reg| {
            assert_eq!(reg, REG_DBA_CBAC);
            Ok(DBA_CBAC_CBARDY_G)
        },
        |reg, val| {
            ops.push((reg, val));
            Ok(())
        },
        |bank, entry| {
            idle_banks.push((bank, entry));
            Ok(())
        },
        Duration::from_millis(10),
    )
    .unwrap();
    assert_eq!(idle_banks, vec![(0, idle), (1, idle)]);
    assert_eq!(
        ops,
        vec![
            (REG_DBA_CPU_CTRL, DBA_CPU_CTRL_FORCE_BWM),
            (REG_DBA_CBAC, 0),
            (REG_DBA_CYCMAPA_G, 0),
            (REG_DBA_CYCMAPB_G, 0),
            (REG_DBA_CBAC, DBA_CBAC_CBAE),
            (REG_DBA_CPU_CTRL, 0),
        ]
    );

    // Not-ready case: times out without setting CBAE=1 and still clears FORCE_BWM.
    let mut ops = Vec::new();
    let err = dba_init_idle_maps_with(
        |reg| {
            assert_eq!(reg, REG_DBA_CBAC);
            Ok(0)
        },
        |reg, val| {
            ops.push((reg, val));
            Ok(())
        },
        |_, _| Ok(()),
        Duration::ZERO,
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert_eq!(
        ops,
        vec![
            (REG_DBA_CPU_CTRL, DBA_CPU_CTRL_FORCE_BWM),
            (REG_DBA_CBAC, 0),
            (REG_DBA_CYCMAPA_G, 0),
            (REG_DBA_CYCMAPB_G, 0),
            (REG_DBA_CPU_CTRL, 0),
        ]
    );
}
