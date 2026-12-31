// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Per-ONU IEEE 802.1Q (TPID 0x8100) interfaces (`fttr1..fttr16`) over kernel
//! `fttr0` (`vid = 0x0100 + onu_id`), reusing the shared OpenWrt VLAN VPORT
//! lifecycle while keeping on-demand per-ONU creation.
#![allow(dead_code)]

use super::resources::RESOURCES;
use crate::platform::{
    openwrt::vport::{self, VlanProtocol, VportProfile},
    zte_zx279201::fpp,
};
use std::{io, sync::atomic::AtomicBool};

pub const NNI_IFACE: &str = "fttr0";
pub use vport::NNI_MTU;
pub const INNER_MTU: u16 = 1500;

const PROFILE: VportProfile = VportProfile {
    nni: NNI_IFACE,
    protocol: VlanProtocol::Dot1Q,
    // Keep recognizing interfaces created by earlier releases.
    alias: "fttrd:g7615av5-vport",
    nni_mtu: NNI_MTU,
};

fn gem_to_vid(gem_id: u16) -> io::Result<u16> {
    if (1..=4094).contains(&gem_id) {
        Ok(gem_id)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("ZX279201 GEM/VID {gem_id:#x} is outside 1..=4094"),
        ))
    }
}

pub fn nni_present() -> bool {
    vport::nni_present(NNI_IFACE)
}

pub const fn gem_vid(onu_id: u8) -> u16 {
    fpp::GPON_ALLOC_ID_DATA_BASE + onu_id as u16
}

pub fn iface_name(onu_id: u8) -> io::Result<&'static str> {
    RESOURCES
        .interface(onu_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "ONU-ID out of range"))
}

pub fn bring_nni_up(stopping: &AtomicBool) -> io::Result<()> {
    vport::bring_nni_up(PROFILE, stopping)
}

pub fn is_owned_port(iface: &str, onu_id: u8) -> bool {
    vport::is_owned_port(PROFILE, iface, gem_vid(onu_id))
}

pub fn is_downstream_port(iface: &str, port_number: u8) -> bool {
    vport::is_downstream_port(PROFILE, &RESOURCES, iface, port_number, gem_to_vid)
}

pub fn set_port_up(onu_id: u8, up: bool) -> io::Result<()> {
    if up {
        vport::ensure_and_set_port_up(PROFILE, &RESOURCES, onu_id, true, gem_to_vid)
    } else {
        vport::set_port_up(PROFILE, &RESOURCES, onu_id, false, gem_to_vid)
    }
}

pub fn bring_all_ports_down() -> io::Result<()> {
    vport::bring_all_ports_down(PROFILE, &RESOURCES, gem_to_vid)
}

pub fn remove_ports() -> io::Result<()> {
    vport::remove_ports(PROFILE, &RESOURCES, gem_to_vid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gem_vid_matches_gpon_data_alloc_ids() {
        assert_eq!(gem_vid(0), 256);
        assert_eq!(gem_vid(1), 257);
        assert_eq!(gem_vid(15), 271);
        assert_eq!(gem_to_vid(256).unwrap(), 256);
        assert_eq!(gem_to_vid(271).unwrap(), 271);
        assert!(gem_to_vid(0).is_err());
        assert!(gem_to_vid(4095).is_err());
        assert_eq!(iface_name(0).unwrap(), "fttr1");
        assert_eq!(iface_name(15).unwrap(), "fttr16");
        assert!(iface_name(16).is_err());
    }
}
