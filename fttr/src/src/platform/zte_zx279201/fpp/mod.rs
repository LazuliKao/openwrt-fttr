// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ZX279201 FPP GPON MAC register map, bus/PLOAM helpers, BWmap
//! scheduler, lifecycle save/restore, and 64-byte OMCI CPU-packet codec.
//!
//! GPON PSYNC `0xb6ab31e0` at `REG_DTX_PSYNC_CFG` (`0x030410`) was
//! verified on reference hardware.
#![allow(dead_code)]

mod bus;
mod bwmap;
mod mac;
mod regs;
mod serdes;
#[cfg(test)]
mod tests;

/// Minimal register I/O boundary used by shared FPP helpers.
pub trait FppRegIo {
    fn reg_read(&self, addr: u32) -> std::io::Result<u32>;
    fn reg_write(&self, addr: u32, value: u32) -> std::io::Result<()>;
    fn with_register_transaction<T>(
        &self,
        run: impl FnOnce() -> std::io::Result<T>,
    ) -> std::io::Result<T>;
}

pub(crate) use bus::read_onu_alarm_word;
pub use bus::{
    dba_bwm_ack, dba_bwm_opt_done, dba_bwm_read, dba_bwm_read_words, dba_bwm_req, dba_bwm_write,
    dba_bwm_write_words, encode_dba_bwmcmd, encode_ursm_ind_cmd, pack_ploamd, poll_ploamu,
    send_assign_alloc_id, send_configure_port_id, send_extended_burst_length, send_ploamd,
    set_gem_dest, set_urx_tcont_entry, ursm_gemport_addr, ursm_ind_read, ursm_ind_read_at,
    ursm_ind_write, ursm_ind_write_at, urx_ind_read, urx_ind_read_words, urx_ind_write,
    urx_ind_write_words, PloamuEntry,
};
pub use bwmap::{
    build_gpon_discovery_bwmap, build_gpon_steady_bwmap, calc_eqd_bits, dba_commit_gpon_bwmap,
    dba_init_idle_maps, dba_map_entry_read, dba_map_entry_write, dba_map_state, dba_map_switch,
    dba_set_cbae, dba_set_map_cycle, dba_wait_switch_done, encode_gpon_bwmap_item, DbaMapState,
    GponBwmapItem,
};
#[cfg(feature = "platform-zte-zx279201")]
pub(super) use mac::{capture_gpon_init_state, configure_gpon_mac};
#[cfg(feature = "platform-zte-zx279201-zwrt")]
pub(super) use mac::{configure_gpon_receiver, init_gpon_scheduler};
pub use mac::{
    decode_omci_eth_frame, encode_omci_eth_frame, init_gpon_mac_native, probe_gpon_dtx,
    set_laser_enabled, DtxProbeResult, DtxTxCfg, MacSnapshot, SavedGponMacState,
};
pub use regs::*;
pub use serdes::{init_gpon_pon_serdes, init_gpon_pon_serdes_native};
