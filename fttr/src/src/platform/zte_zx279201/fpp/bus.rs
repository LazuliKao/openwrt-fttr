// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Indirect memory bus helpers (DBA/URX/URSM) and GPON PLOAMd/PLOAMu access.

use super::{regs::*, FppRegIo};
use std::{
    io, thread,
    time::{Duration, Instant},
};

/// Pack a 12-byte GPON downstream PLOAM message into `dplm_data0..2`.
pub fn pack_ploamd(onu_id: u8, msg_id: u8, payload: &[u8; 10]) -> [u32; 3] {
    let d0 = u32::from_be_bytes([onu_id, msg_id, payload[0], payload[1]]);
    let d1 = u32::from_be_bytes([payload[2], payload[3], payload[4], payload[5]]);
    let d2 = u32::from_be_bytes([payload[6], payload[7], payload[8], payload[9]]);
    [d0, d1, d2]
}

fn wait_ploamd_idle(mut read: impl FnMut() -> io::Result<u32>) -> io::Result<u32> {
    let deadline = Instant::now() + PLOAMD_TIMEOUT;
    loop {
        let ctl = read()?;
        if ctl & PLOAMD_BUSY == 0 {
            return Ok(ctl);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("dplm_ctl stayed busy: 0x{ctl:08x}"),
            ));
        }
        thread::sleep(Duration::from_micros(200));
    }
}

pub(super) fn ploamd_trigger(repeats: u8) -> io::Result<u32> {
    if !(1..=3).contains(&repeats) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "GPON PLOAM repeats must be 1..=3",
        ));
    }
    Ok((u32::from(repeats) << 1) | PLOAMD_BUSY)
}

pub(super) fn require_ploamd_idle(ctrl: u32) -> io::Result<()> {
    if ctrl & PLOAMD_BUSY != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("dplm_ctl is busy: 0x{ctrl:08x}"),
        ));
    }
    Ok(())
}

pub(super) fn send_ploamd_locked(
    dev: &impl FppRegIo,
    data: [u32; 3],
    ctrl: u32,
) -> io::Result<u32> {
    send_ploamd_transaction(
        |reg| dev.reg_read(reg),
        |reg, value| dev.reg_write(reg, value),
        data,
        ctrl,
    )
}

pub(super) fn send_ploamd_transaction(
    mut read: impl FnMut(u32) -> io::Result<u32>,
    mut write: impl FnMut(u32, u32) -> io::Result<()>,
    [d0, d1, d2]: [u32; 3],
    ctrl: u32,
) -> io::Result<u32> {
    require_ploamd_idle(read(REG_PLOAMD_CTRL)?)?;
    write(REG_PLOAMD_DATA0, d0)?;
    write(REG_PLOAMD_DATA1, d1)?;
    write(REG_PLOAMD_DATA2, d2)?;
    require_ploamd_idle(read(REG_PLOAMD_CTRL)?)?;
    write(REG_PLOAMD_CTRL, ctrl)?;
    wait_ploamd_idle(|| read(REG_PLOAMD_CTRL))
}

/// Submit a GPON downstream PLOAM and wait for `dplm_sta` to clear.
pub fn send_ploamd(
    dev: &impl FppRegIo,
    onu_id: u8,
    msg_id: u8,
    payload: &[u8; 10],
    repeats: u8,
) -> io::Result<u32> {
    let ctrl = ploamd_trigger(repeats)?;
    let data = pack_ploamd(onu_id, msg_id, payload);
    dev.with_register_transaction(|| send_ploamd_locked(dev, data, ctrl))
}

/// Send ITU-T G.984.3 `Extended_Burst_Length` (`0x14`).
pub fn send_extended_burst_length(
    dev: &impl FppRegIo,
    onu_id: u8,
    pre_ranged: u8,
    ranged: u8,
) -> io::Result<u32> {
    let mut payload = [0u8; 10];
    payload[0] = pre_ranged;
    payload[1] = ranged;
    send_ploamd(dev, onu_id, PLOAM_MSG_EXT_BURST_LEN, &payload, 3)
}

/// Send ITU-T G.984.3 `Configure_Port-ID` (`0x0e`) to activate/deactivate an OMCC GEM.
pub fn send_configure_port_id(
    dev: &impl FppRegIo,
    onu_id: u8,
    gem_port: u16,
    activate: bool,
) -> io::Result<u32> {
    let mut payload = [0u8; 10];
    payload[0] = u8::from(activate);
    payload[1] = (gem_port >> 4) as u8;
    payload[2] = ((gem_port & 0x0f) << 4) as u8;
    send_ploamd(dev, onu_id, PLOAM_MSG_CONFIGURE_PORT_ID, &payload, 3)
}

/// Send ITU-T G.984.3 `Assign_Alloc-ID` (`0x0a`) for a GPON GEM T-CONT.
pub fn send_assign_alloc_id(dev: &impl FppRegIo, onu_id: u8, alloc_id: u16) -> io::Result<u32> {
    let mut payload = [0u8; 10];
    payload[0] = (alloc_id >> 4) as u8;
    payload[1] = ((alloc_id & 0x0f) << 4) as u8;
    payload[2] = 0x01; // GPON GEM payload
    send_ploamd(dev, onu_id, PLOAM_MSG_ASSIGN_ALLOC_ID, &payload, 3)
}

/// Wait for bit 0 of an indirect-access status register to assert.
fn wait_ind_done(dev: &impl FppRegIo, sta_reg: u32, label: &str) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(10);
    loop {
        if dev.reg_read(sta_reg)? & 1 != 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{label} indirect access timeout"),
            ));
        }
        thread::sleep(Duration::from_micros(50));
    }
}

/// Encode a `dba_bwmcmd` (`0x030a05`) word: `[28]=read`, `[27:20]=mem_id`, `[19:0]=addr`.
pub fn encode_dba_bwmcmd(is_read: bool, mem_id: u8, addr: u32) -> u32 {
    (u32::from(is_read) << 28) | (u32::from(mem_id) << 20) | (addr & 0x000f_ffff)
}

/// Read one entry from the TDMDBA indirect memory space (legacy 2-word helper).
pub fn dba_bwm_read(dev: &impl FppRegIo, mem_id: u8, addr: u32) -> io::Result<(u32, u32)> {
    let words = dba_bwm_read_words(dev, mem_id, addr, 2)?;
    Ok((words[0], words[1]))
}

/// Read `count` (1..=7) words from the TDMDBA/TDBA indirect memory space.
pub fn dba_bwm_read_words(
    dev: &impl FppRegIo,
    mem_id: u8,
    addr: u32,
    count: usize,
) -> io::Result<Vec<u32>> {
    if !(1..=7).contains(&count) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "dba_bwm word count must be 1..=7",
        ));
    }
    dev.with_register_transaction(|| {
        dev.reg_write(REG_DBA_BWMCMD, encode_dba_bwmcmd(true, mem_id, addr))?;
        wait_ind_done(dev, REG_DBA_BWMST, "dba_bwm")?;
        let mut out = vec![0u32; count];
        for i in 0..count {
            out[count - 1 - i] = dev.reg_read(REG_DBA_BWMDAT0 + i as u32)?;
        }
        Ok(out)
    })
}

/// Write one entry into the TDMDBA indirect memory space (legacy 2-word helper).
pub fn dba_bwm_write(
    dev: &impl FppRegIo,
    mem_id: u8,
    addr: u32,
    data0: u32,
    data1: u32,
) -> io::Result<()> {
    dba_bwm_write_words(dev, mem_id, addr, &[data0, data1])
}

/// Write 1..=7 words into the TDMDBA/TDBA indirect memory space:
/// write `cmd` first, then `data` from the highest register down to
/// `bwmdat0` (which triggers commit), then poll `sta`.
pub fn dba_bwm_write_words(
    dev: &impl FppRegIo,
    mem_id: u8,
    addr: u32,
    words: &[u32],
) -> io::Result<()> {
    if !(1..=7).contains(&words.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "dba_bwm word count must be 1..=7",
        ));
    }
    dev.with_register_transaction(|| {
        dev.reg_write(REG_DBA_BWMCMD, encode_dba_bwmcmd(false, mem_id, addr))?;
        for (i, &w) in words.iter().enumerate() {
            let reg_off = (words.len() - 1 - i) as u32;
            dev.reg_write(REG_DBA_BWMDAT0 + reg_off, w)?;
        }
        wait_ind_done(dev, REG_DBA_BWMST, "dba_bwm")
    })
}

/// TDMDBA CPU bandwidth-map access handshake (`tdmdba_bwm_req` @ `0x26c7b0`).
pub fn dba_bwm_req(dev: &impl FppRegIo) -> io::Result<()> {
    dev.with_register_transaction(|| {
        let mut ctrl = dev.reg_read(REG_DBA_CPU_CTRL)?;
        ctrl |= DBA_CPU_CTRL_REQ_BWM;
        ctrl &= !DBA_CPU_CTRL_TBL_REQ;
        dev.reg_write(REG_DBA_CPU_CTRL, ctrl)
    })
}

/// Poll `dba_chs.ctrl2reg_ch_sel` (`0x030b00` bit 0) (`tdmdba_bwm_ack` @ `0x26c8ac`).
pub fn dba_bwm_ack(dev: &impl FppRegIo, timeout: Duration) -> io::Result<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        let chs = dev.reg_read(REG_DBA_CHS)?;
        if chs & DBA_CHS_CH_SEL != 0 {
            return Ok(chs);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("dba_chs ch_sel timeout: 0x{chs:08x}"),
            ));
        }
        thread::sleep(Duration::from_micros(200));
    }
}

/// Release CPU bandwidth-map access (`tdmdba_bwm_opt_done` @ `0x26cbd4`).
pub fn dba_bwm_opt_done(dev: &impl FppRegIo) -> io::Result<()> {
    dev.with_register_transaction(|| {
        let ctrl = dev.reg_read(REG_DBA_CPU_CTRL)?;
        dev.reg_write(REG_DBA_CPU_CTRL, ctrl & !DBA_CPU_CTRL_REQ_BWM)
    })
}

/// Compute the indirect `rsm_des` offset for a GPON GEM port (`< 0x800` vs `>= 0x800`).
pub fn ursm_gemport_addr(gem_id: u16) -> u32 {
    if gem_id < 0x800 {
        URSM_RSM_DES_0_BASE + u32::from(gem_id)
    } else {
        URSM_RSM_DES_1_BASE + u32::from(gem_id)
    }
}

/// Encode a `ursm_ind_cmd` (`0x041005`) word: `[29]=read`, `[28:20]=mem_id`, `[19:0]=addr`.
pub fn encode_ursm_ind_cmd(is_read: bool, mem_id: u16, addr: u32) -> u32 {
    (u32::from(is_read) << 29) | (u32::from(mem_id & 0x1ff) << 20) | (addr & 0x000f_ffff)
}

/// Read one 32-bit word from the URSM indirect memory space.
pub fn ursm_ind_read(dev: &impl FppRegIo, mem_id: u16, addr: u32) -> io::Result<u32> {
    ursm_ind_read_at(
        dev,
        REG_URSM_IND_CMD_G_FPP,
        REG_URSM_IND_STA_G_FPP,
        REG_URSM_IND_DATA0_G_FPP,
        mem_id,
        addr,
    )
}

pub fn ursm_ind_read_at(
    dev: &impl FppRegIo,
    cmd_reg: u32,
    sta_reg: u32,
    data0_reg: u32,
    mem_id: u16,
    addr: u32,
) -> io::Result<u32> {
    dev.with_register_transaction(|| {
        dev.reg_write(cmd_reg, encode_ursm_ind_cmd(true, mem_id, addr))?;
        wait_ind_done(dev, sta_reg, "ursm_ind")?;
        dev.reg_read(data0_reg)
    })
}

/// Write one 32-bit word into the URSM indirect memory space.
pub fn ursm_ind_write(dev: &impl FppRegIo, mem_id: u16, addr: u32, data0: u32) -> io::Result<()> {
    ursm_ind_write_at(
        dev,
        REG_URSM_IND_CMD_G_FPP,
        REG_URSM_IND_STA_G_FPP,
        REG_URSM_IND_DATA0_G_FPP,
        mem_id,
        addr,
        data0,
    )
}

pub fn ursm_ind_write_at(
    dev: &impl FppRegIo,
    cmd_reg: u32,
    sta_reg: u32,
    data0_reg: u32,
    mem_id: u16,
    addr: u32,
    data0: u32,
) -> io::Result<()> {
    dev.with_register_transaction(|| {
        dev.reg_write(cmd_reg, encode_ursm_ind_cmd(false, mem_id, addr))?;
        dev.reg_write(data0_reg, data0)?;
        wait_ind_done(dev, sta_reg, "ursm_ind")
    })
}

/// Configure upstream URSM destination for a GPON GEM port (`< 0x800` -> `mem_id = 1`).
pub fn set_gem_dest(dev: &impl FppRegIo, gem_port: u16, dest: u8) -> io::Result<()> {
    let mem_id = if gem_port < 0x800 { 1 } else { 0x11 };
    ursm_ind_write(
        dev,
        mem_id,
        u32::from(gem_port & 0x07ff),
        u32::from(dest & 0x7),
    )
}

/// Read one 32-bit word from the URX indirect memory space (`0x030205..0x030207`).
pub fn urx_ind_read(dev: &impl FppRegIo, mem_id: u8, addr: u32) -> io::Result<u32> {
    Ok(urx_ind_read_words(dev, mem_id, addr, 1)?[0])
}

pub(crate) fn read_onu_alarm_word(dev: &impl FppRegIo, onu_id: u8) -> io::Result<u32> {
    if onu_id >= URX_ONU_ALARM_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ONU-ID outside URX alarm table",
        ));
    }
    urx_ind_read(dev, URX_ONU_ALARM_MEM_ID, u32::from(onu_id))
}

/// Read `count` (1..=5) words from the URX indirect memory space.
pub fn urx_ind_read_words(
    dev: &impl FppRegIo,
    mem_id: u8,
    addr: u32,
    count: usize,
) -> io::Result<Vec<u32>> {
    if !(1..=5).contains(&count) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "urx_ind word count must be 1..=5",
        ));
    }
    dev.with_register_transaction(|| {
        dev.reg_write(REG_URX_IND_CMD, encode_dba_bwmcmd(true, mem_id, addr))?;
        wait_ind_done(dev, REG_URX_IND_STA, "urx_ind")?;
        let mut out = vec![0u32; count];
        for i in 0..count {
            out[count - 1 - i] = dev.reg_read(REG_URX_IND_DATA0 + i as u32)?;
        }
        Ok(out)
    })
}

/// Write one entry in `urx_tcont_entry` (`mem_id = 3`): bit 8 = `tconten`, bits `[7:0]` = `onuid`.
pub fn set_urx_tcont_entry(
    dev: &impl FppRegIo,
    alloc_id: u16,
    onu_id: u8,
    enable: bool,
) -> io::Result<()> {
    let val = if enable {
        (1u32 << 8) | u32::from(onu_id)
    } else {
        0
    };
    urx_ind_write(dev, URX_TCONT_MEM_ID, u32::from(alloc_id & 0x0fff), val)
}

/// Write one 32-bit word into the URX indirect memory space (`0x030205..0x030207`).
pub fn urx_ind_write(dev: &impl FppRegIo, mem_id: u8, addr: u32, data0: u32) -> io::Result<()> {
    urx_ind_write_words(dev, mem_id, addr, &[data0])
}

/// Write 1..=5 words into the URX indirect memory space.
pub fn urx_ind_write_words(
    dev: &impl FppRegIo,
    mem_id: u8,
    addr: u32,
    words: &[u32],
) -> io::Result<()> {
    if !(1..=5).contains(&words.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "urx_ind word count must be 1..=5",
        ));
    }
    dev.with_register_transaction(|| {
        dev.reg_write(REG_URX_IND_CMD, encode_dba_bwmcmd(false, mem_id, addr))?;
        for (i, &w) in words.iter().enumerate() {
            let reg_off = (words.len() - 1 - i) as u32;
            dev.reg_write(REG_URX_IND_DATA0 + reg_off, w)?;
        }
        wait_ind_done(dev, REG_URX_IND_STA, "urx_ind")
    })
}

/// Decoded GPON upstream PLOAMu message and hardware timing metadata from `upppfdt0..5`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PloamuEntry {
    pub onu_id: u8,
    pub msg_id: u8,
    pub payload: [u8; 10],
    pub crc: u8,
    pub bit_shift: u8,
    pub is_sn_response: bool,
    pub crc_error: bool,
    pub is_ranging: bool,
    pub actual_frame: u8,
    pub expected_frame: u8,
    pub expected_start: u16,
    pub actual_start: u16,
    pub vendor_ind: u8,
}

impl PloamuEntry {
    pub fn decode(words: [u32; 6]) -> Self {
        let [w0, w1, w2, w3, w4, w5] = words;
        let b0 = w0.to_be_bytes();
        let b1 = w1.to_be_bytes();
        let b2 = w2.to_be_bytes();
        let mut payload = [0u8; 10];
        payload[0..2].copy_from_slice(&b0[2..4]);
        payload[2..6].copy_from_slice(&b1);
        payload[6..10].copy_from_slice(&b2);
        Self {
            onu_id: b0[0],
            msg_id: b0[1],
            payload,
            crc: (w3 >> 24) as u8,
            bit_shift: ((w3 >> 13) & 0x7) as u8,
            is_sn_response: (w3 & (1 << 10)) != 0,
            crc_error: (w3 & (1 << 9)) != 0,
            is_ranging: (w3 & (1 << 8)) != 0,
            actual_frame: ((w3 >> 4) & 0xf) as u8,
            expected_frame: (w3 & 0xf) as u8,
            expected_start: (w4 >> 16) as u16,
            actual_start: (w4 & 0xffff) as u16,
            vendor_ind: (w5 & 0xff) as u8,
        }
    }

    /// If this is an ITU-T G.984.3 `Serial_Number_ONU` (`0x01`), return `(vendor[4], serial[4])`.
    pub fn serial_number(&self) -> Option<([u8; 4], [u8; 4])> {
        if self.msg_id != PLOAMU_MSG_SN_ONU || self.crc_error {
            return None;
        }
        let mut vendor = [0u8; 4];
        let mut serial = [0u8; 4];
        vendor.copy_from_slice(&self.payload[0..4]);
        serial.copy_from_slice(&self.payload[4..8]);
        Some((vendor, serial))
    }
}

/// Poll `upppfdts` (`0x03022c`) bit 0, read one PLOAMu entry, and write `1` to pop it.
pub fn poll_ploamu(dev: &impl FppRegIo) -> io::Result<Option<PloamuEntry>> {
    dev.with_register_transaction(|| {
        if dev.reg_read(REG_UPPPFDTS)? & 1 == 0 {
            return Ok(None);
        }
        let words = [
            dev.reg_read(REG_UPPPFDT0)?,
            dev.reg_read(REG_UPPPFDT1)?,
            dev.reg_read(REG_UPPPFDT2)?,
            dev.reg_read(REG_UPPPFDT3)?,
            dev.reg_read(REG_UPPPFDT4)?,
            dev.reg_read(REG_UPPPFDT5)?,
        ];
        dev.reg_write(REG_UPPPFDTS, 1)?;
        Ok(Some(PloamuEntry::decode(words)))
    })
}
