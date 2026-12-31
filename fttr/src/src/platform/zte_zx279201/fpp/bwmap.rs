// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Double-buffered GPON TDMDBA bandwidth map encoding and commit helpers.

use super::FppRegIo;
use super::{
    bus::{dba_bwm_ack, dba_bwm_opt_done, dba_bwm_read, dba_bwm_req, dba_bwm_write, PloamuEntry},
    regs::*,
};
use std::{
    io, thread,
    time::{Duration, Instant},
};

/// Snapshot of the double-buffered GPON bandwidth map control/status registers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DbaMapState {
    pub cbac: u32,
    pub cbas: u32,
    pub cycle_a: u32,
    pub cycle_b: u32,
}

impl DbaMapState {
    pub fn active_map(self) -> u8 {
        u8::from(self.cbas & DBA_CBAS_ACTMAP != 0)
    }

    pub fn inactive_map(self) -> u8 {
        1 - self.active_map()
    }

    pub fn switch_pending(self) -> bool {
        self.cbac & DBA_CBAC_SWOVR != 0
    }
}

/// Read the GPON DBA map control/status state (`Drv_Tdmdba_GetMapCfg`).
pub fn dba_map_state(dev: &impl FppRegIo) -> io::Result<DbaMapState> {
    Ok(DbaMapState {
        cbac: dev.reg_read(REG_DBA_CBAC)?,
        cbas: dev.reg_read(REG_DBA_CBAS)?,
        cycle_a: dev.reg_read(REG_DBA_CYCMAPA_G)?,
        cycle_b: dev.reg_read(REG_DBA_CYCMAPB_G)?,
    })
}

/// Program `cyccon_g` (bits `[11:0]`) in `dba_cycmapa_g` or `dba_cycmapb_g`.
pub fn dba_set_map_cycle(dev: &impl FppRegIo, map_id: u8, cycles: u16) -> io::Result<()> {
    let reg = if map_id == 0 {
        REG_DBA_CYCMAPA_G
    } else {
        REG_DBA_CYCMAPB_G
    };
    dev.with_register_transaction(|| {
        let cur = dev.reg_read(reg)?;
        let next = (cur & !DBA_CYCMAP_CYCCON_MASK) | u32::from(cycles & 0x0fff);
        dev.reg_write(reg, next)
    })
}

/// Enable or disable GPON DBA BWmap engine (`dba_cbac.cbae`).
pub fn dba_set_cbae(dev: &impl FppRegIo, enabled: bool) -> io::Result<()> {
    dev.with_register_transaction(|| {
        let cbac = dev.reg_read(REG_DBA_CBAC)?;
        if enabled && cbac & DBA_CBAC_CBARDY_G == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("dba_cbac cbardy_g is not ready: 0x{cbac:08x}"),
            ));
        }
        let next = if enabled {
            (cbac & DBA_CBAC_RW_MASK) | DBA_CBAC_CBAE
        } else {
            cbac & DBA_CBAC_RW_MASK & !DBA_CBAC_CBAE
        };
        dev.reg_write(REG_DBA_CBAC, next)
    })
}

/// Trigger a GPON double-buffer bandwidth map switch (`Drv_Tdmdba_MapSwitch`).
pub fn dba_map_switch(dev: &impl FppRegIo) -> io::Result<()> {
    dev.with_register_transaction(|| {
        let cbac = dev.reg_read(REG_DBA_CBAC)?;
        if cbac & DBA_CBAC_SWOVR != 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("dba_cbac switch already pending: 0x{cbac:08x}"),
            ));
        }
        dev.reg_write(REG_DBA_CBAC, (cbac & DBA_CBAC_RW_MASK) | DBA_CBAC_SWOVR)
    })
}

/// Wait for `dba_cbac.swovr` to clear after switching BWmap buffers.
pub fn dba_wait_switch_done(dev: &impl FppRegIo, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let cbac = dev.reg_read(REG_DBA_CBAC)?;
        if cbac & DBA_CBAC_SWOVR == 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("dba_cbac swovr timeout: 0x{cbac:08x}"),
            ));
        }
        thread::sleep(Duration::from_micros(200));
    }
}

/// Program a complete BWmap table onto the inactive buffer, set its cycle count,
/// ensure `cbae=1`, and trigger `swovr`.
pub fn dba_commit_gpon_bwmap(
    dev: &impl FppRegIo,
    entries: &[(u32, u32)],
    cycles: u16,
) -> io::Result<u8> {
    if entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "BWmap must contain at least one entry",
        ));
    }
    dba_bwm_req(dev)?;
    let res: io::Result<u8> = (|| {
        dba_bwm_ack(dev, Duration::from_millis(50))?;
        dba_wait_switch_done(dev, Duration::from_millis(50))?;
        let st = dba_map_state(dev)?;
        let target = st.inactive_map();
        let act_cyc_reg = if target == 0 {
            REG_DBA_CYCMAPB_G
        } else {
            REG_DBA_CYCMAPA_G
        };
        let deadline = Instant::now() + Duration::from_millis(50);
        while dev.reg_read(act_cyc_reg)? & 0x0fff_0000 != 0 {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "active BWmap countdown did not reach zero",
                ));
            }
            thread::sleep(Duration::from_micros(200));
        }
        for (idx, &(w0, w1)) in entries.iter().enumerate() {
            dba_map_entry_write(dev, target, idx as u32, w0, w1)?;
        }
        dba_set_map_cycle(dev, target, cycles)?;
        dba_set_cbae(dev, true)?;
        dba_map_switch(dev)?;
        Ok(target)
    })();
    let _ = dba_bwm_opt_done(dev);
    res
}

/// Initialize both GPON DBA BWmap banks with an idle terminating entry.
pub(super) fn dba_init_idle_maps_with(
    mut read: impl FnMut(u32) -> io::Result<u32>,
    mut write: impl FnMut(u32, u32) -> io::Result<()>,
    mut write_idle: impl FnMut(u8, (u32, u32)) -> io::Result<()>,
    timeout: Duration,
) -> io::Result<()> {
    let idle = GponBwmapItem::idle_end().encode();
    write(REG_DBA_CPU_CTRL, DBA_CPU_CTRL_FORCE_BWM)?;
    let res = (|| {
        // Clear any stale CBAE/SWOVR unconditionally.
        write(REG_DBA_CBAC, 0)?;
        for bank in 0..2u8 {
            write_idle(bank, idle)?;
        }
        write(REG_DBA_CYCMAPA_G, 0)?;
        write(REG_DBA_CYCMAPB_G, 0)?;
        // `cbardy_g` is read-only; do not set CBAE=1 until the bank is ready.
        let deadline = Instant::now() + timeout;
        loop {
            let cbac = read(REG_DBA_CBAC)?;
            if cbac & DBA_CBAC_CBARDY_G != 0 {
                return write(REG_DBA_CBAC, (cbac & DBA_CBAC_RW_MASK) | DBA_CBAC_CBAE);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("dba_cbac cbardy_g not ready: 0x{cbac:08x}"),
                ));
            }
            thread::sleep(Duration::from_micros(200));
        }
    })();
    match (res, write(REG_DBA_CPU_CTRL, 0)) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(err)) | (Err(err), Ok(())) => Err(err),
        (Err(err), Err(clear_err)) => Err(io::Error::new(
            err.kind(),
            format!("{err}; clear dba_cpu_ctrl failed: {clear_err}"),
        )),
    }
}

/// Initialize both GPON DBA BWmap banks with an idle terminating entry.
pub fn dba_init_idle_maps(dev: &impl FppRegIo) -> io::Result<()> {
    dba_init_idle_maps_with(
        |reg| dev.reg_read(reg),
        |reg, val| dev.reg_write(reg, val),
        |bank, idle| dba_map_entry_write(dev, bank, 0, idle.0, idle.1),
        Duration::from_millis(50),
    )
}

/// Read raw BWmap entry from `mapa_gpon` (`mem_id=0`) or `mapb_gpon` (`mem_id=1`).
pub fn dba_map_entry_read(dev: &impl FppRegIo, map_id: u8, index: u32) -> io::Result<(u32, u32)> {
    let mem_id = if map_id == 0 {
        DBA_MAPA_GPON_MEM_ID
    } else {
        DBA_MAPB_GPON_MEM_ID
    };
    dba_bwm_read(dev, mem_id, index)
}

/// Write raw BWmap entry into `mapa_gpon` (`mem_id=0`) or `mapb_gpon` (`mem_id=1`).
pub fn dba_map_entry_write(
    dev: &impl FppRegIo,
    map_id: u8,
    index: u32,
    w0: u32,
    w1: u32,
) -> io::Result<()> {
    let mem_id = if map_id == 0 {
        DBA_MAPA_GPON_MEM_ID
    } else {
        DBA_MAPB_GPON_MEM_ID
    };
    dba_bwm_write(dev, mem_id, index, w0, w1)
}

/// Hardware bit-exact 64-bit GPON BWmap item matching
/// `g_ponmac_gpon_tdba_indir_mapa_gpon_reg` (`0x5b7f3c`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GponBwmapItem {
    pub first_of_burst: bool,
    pub last_of_burst: bool,
    pub empty_access: bool,
    pub sn_access: bool,
    pub rang_access: bool,
    pub rang_win: bool,
    pub end_of_map: bool,
    pub end_of_frame: bool,
    pub alloc_id: u16,
    pub pls: bool,
    pub ploam_en: bool,
    pub fec: bool,
    pub dbr: u8,
    pub fwi: bool,
    pub burst_profile: u8,
    pub start_time: u16,
    pub stop_time: u16,
}

impl GponBwmapItem {
    pub fn encode(self) -> (u32, u32) {
        let mut w0 = 0u32;
        if self.first_of_burst {
            w0 |= 1 << 31;
        }
        if self.last_of_burst {
            w0 |= 1 << 30;
        }
        if self.empty_access {
            w0 |= 1 << 29;
        }
        if self.sn_access {
            w0 |= 1 << 28;
        }
        if self.rang_access {
            w0 |= 1 << 27;
        }
        if self.rang_win {
            w0 |= 1 << 26;
        }
        if self.end_of_map {
            w0 |= 1 << 25;
        }
        if self.end_of_frame {
            w0 |= 1 << 24;
        }
        w0 |= u32::from(self.alloc_id & 0x0fff) << 12;
        if self.pls {
            w0 |= 1 << 11;
        }
        if self.ploam_en {
            w0 |= 1 << 10;
        }
        if self.fec {
            w0 |= 1 << 9;
        }
        w0 |= u32::from(self.dbr & 0x3) << 7;
        if self.fwi {
            w0 |= 1 << 6;
        }
        w0 |= u32::from(self.burst_profile & 0x3);
        let w1 = (u32::from(self.start_time) << 16) | u32::from(self.stop_time);
        (w0, w1)
    }

    /// Cold-boot empty terminating entry (`0x23000000, 0x00000000` observed live).
    pub fn idle_end() -> Self {
        Self {
            empty_access: true,
            end_of_map: true,
            end_of_frame: true,
            ..Self::default()
        }
    }
}

/// Encode a single 8-byte GPON BWmap item matching `g_ponmac_gpon_tdba_indir_mapa_gpon_reg`.
pub fn encode_gpon_bwmap_item(
    alloc_id: u16,
    sstart: u16,
    sstop: u16,
    send_ploamu: bool,
    dbru: bool,
    fec: bool,
    burst_profile: u8,
) -> (u32, u32) {
    GponBwmapItem {
        first_of_burst: true,
        last_of_burst: true,
        alloc_id,
        ploam_en: send_ploamu,
        dbr: u8::from(dbru),
        fec,
        burst_profile,
        start_time: sstart,
        stop_time: sstop,
        ..GponBwmapItem::default()
    }
    .encode()
}

/// Compute ITU-T G.984.3 equalization delay (in bits).
pub fn calc_eqd_bits(entry: &PloamuEntry) -> u32 {
    let exp_frm = i64::from(entry.expected_frame) + i64::from(GPON_TEQD_FRAMES);
    let mut act_frm = i64::from(entry.actual_frame);
    if act_frm < i64::from(entry.expected_frame) {
        act_frm += 16;
    }
    let eqd = (exp_frm - act_frm) * GPON_FRAME_BITS
        + (i64::from(entry.expected_start) - i64::from(entry.actual_start)) * 8
        - i64::from(entry.bit_shift);
    eqd.max(0) as u32
}

/// Build a steady-state GPON BWmap sharing one 19440-byte frame across online ONUs.
pub fn build_gpon_steady_bwmap(onus: &[(u8, bool)]) -> Vec<(u32, u32)> {
    if onus.is_empty() {
        return vec![GponBwmapItem::idle_end().encode()];
    }
    let n_on = onus.len() as u32;
    let n_svc = onus.iter().filter(|&&(_, svc)| svc).count() as u32;
    let omcc_only = u32::from(GPON_OMCI_GRANT_LEN + GPON_BURST_GAP);
    let share = if n_svc > 0 {
        (19300u32 - 64u32 - (n_on - n_svc) * omcc_only) / n_svc
    } else {
        omcc_only
    } as u16;
    let mut s1 = 64u16;
    let mut map = Vec::with_capacity(onus.len() * 2);
    for (idx, &(onu_id, svc)) in onus.iter().enumerate() {
        let is_last = idx + 1 == onus.len();
        let s2 = s1 + GPON_OMCI_GRANT_LEN;
        if !svc {
            map.push(
                GponBwmapItem {
                    first_of_burst: true,
                    last_of_burst: true,
                    end_of_frame: is_last,
                    end_of_map: is_last,
                    alloc_id: u16::from(onu_id),
                    ploam_en: true,
                    start_time: s1,
                    stop_time: s2 - 1,
                    ..GponBwmapItem::default()
                }
                .encode(),
            );
            s1 += omcc_only as u16;
            continue;
        }
        let e2 = s1 + share - GPON_BURST_GAP - 1;
        map.push(
            GponBwmapItem {
                first_of_burst: true,
                alloc_id: u16::from(onu_id),
                ploam_en: true,
                start_time: s1,
                stop_time: s2 - 1,
                ..GponBwmapItem::default()
            }
            .encode(),
        );
        map.push(
            GponBwmapItem {
                last_of_burst: true,
                end_of_frame: is_last,
                end_of_map: is_last,
                alloc_id: GPON_ALLOC_ID_DATA_BASE + u16::from(onu_id),
                start_time: s2,
                stop_time: e2,
                ..GponBwmapItem::default()
            }
            .encode(),
        );
        s1 += share;
    }
    map
}

/// Build a 4-entry quiet-window GPON BWmap for SN acquisition (`alloc_id = 254`)
/// or ranging (`alloc_id = onu_id`).
pub fn build_gpon_discovery_bwmap(alloc_id: u16, is_sn_window: bool) -> Vec<(u32, u32)> {
    const QUIET_ALLOC: u16 = 0x00ff;
    let frame0 = GponBwmapItem {
        first_of_burst: true,
        rang_win: true,
        end_of_frame: true,
        alloc_id: QUIET_ALLOC,
        start_time: 30,
        stop_time: GPON_FRAME_BYTES - 1,
        ..GponBwmapItem::default()
    };
    let pre = GponBwmapItem {
        rang_win: true,
        alloc_id: QUIET_ALLOC,
        start_time: 0,
        stop_time: GPON_SN_WIN_START - 1,
        ..GponBwmapItem::default()
    };
    let grant = GponBwmapItem {
        first_of_burst: true,
        last_of_burst: true,
        sn_access: is_sn_window,
        rang_access: !is_sn_window,
        alloc_id,
        ploam_en: true,
        start_time: GPON_SN_WIN_START,
        stop_time: GPON_SN_WIN_STOP,
        ..GponBwmapItem::default()
    };
    let guard = GponBwmapItem {
        last_of_burst: true,
        rang_win: true,
        end_of_map: true,
        end_of_frame: true,
        alloc_id: QUIET_ALLOC,
        start_time: GPON_SN_WIN_STOP + 1,
        stop_time: GPON_RANGING_GUARD_STOP,
        ..GponBwmapItem::default()
    };
    vec![
        frame0.encode(),
        pre.encode(),
        grant.encode(),
        guard.encode(),
    ]
}
