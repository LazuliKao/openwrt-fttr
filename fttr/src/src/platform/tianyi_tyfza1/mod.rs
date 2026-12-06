// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

use super::adapter::{
    IdentificationStatus, PlatformAdapter, PlatformDescriptor, PlatformId, PlatformImplementation,
};

#[cfg(feature = "platform-tianyi-tyfza1")]
mod backend;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub(crate) mod diagnostics;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub mod fpga;
#[cfg(feature = "platform-tianyi-tyfza1")]
mod health;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub mod omci;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub mod optical;
#[cfg(feature = "platform-tianyi-tyfza1")]
mod port_gate;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub(crate) mod runtime;
#[cfg(feature = "platform-tianyi-tyfza1")]
mod ubus;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub(crate) mod vport;

#[cfg(feature = "platform-tianyi-tyfza1")]
pub const ONU_COUNT: usize = 16;

#[cfg(feature = "platform-tianyi-tyfza1")]
const ONU_IDS: [u8; ONU_COUNT] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

#[cfg(feature = "platform-tianyi-tyfza1")]
const DOWNSTREAM_INTERFACES: [&str; ONU_COUNT] = [
    "fttr1", "fttr2", "fttr3", "fttr4", "fttr5", "fttr6", "fttr7", "fttr8", "fttr9", "fttr10",
    "fttr11", "fttr12", "fttr13", "fttr14", "fttr15", "fttr16",
];

#[cfg(feature = "platform-tianyi-tyfza1")]
const fn allocations() -> [super::resources::OnuResources; ONU_COUNT] {
    let mut entries = [super::resources::OnuResources {
        onu_id: 0,
        alloc_id: 0,
        gem_id: 0,
        interface: None,
    }; ONU_COUNT];
    let mut index = 0;
    while index < entries.len() {
        entries[index] = super::resources::OnuResources {
            onu_id: index as u8,
            // Cane 2.5G FPGA hardware Alloc-ID = 257 + 8*slot, GEM-ID / S-TAG = 256 + slot.
            alloc_id: 257 + 8 * (index as u16),
            gem_id: 256 + index as u16,
            interface: Some(DOWNSTREAM_INTERFACES[index]),
        };
        index += 1;
    }
    entries
}

#[cfg(feature = "platform-tianyi-tyfza1")]
const fn pango_gen1_allocations() -> [super::resources::OnuResources; ONU_COUNT] {
    let mut entries = [super::resources::OnuResources {
        onu_id: 0,
        alloc_id: 0,
        gem_id: 0,
        interface: None,
    }; ONU_COUNT];
    let mut index = 0;
    while index < entries.len() {
        let hw_slot = fpga::hw_slot_for(fpga::FpgaGeneration::PangoGen1, index as u8) as u16;
        // Stock Pango P2GL (`0x23091441`) allocates hardware slots 63 down to 48
        // with Alloc-ID / GEM-ID / 802.1Q S-TAG = 256 + hw_slot (`319..=304`),
        // matching `EXTERNAL_SWITCH_PVID_START = 304` and `max_allocId = 319`.
        entries[index] = super::resources::OnuResources {
            onu_id: index as u8,
            alloc_id: 256 + hw_slot,
            gem_id: 256 + hw_slot,
            interface: Some(DOWNSTREAM_INTERFACES[index]),
        };
        index += 1;
    }
    entries
}

#[cfg(feature = "platform-tianyi-tyfza1")]
pub const RESOURCES: super::resources::Resources = super::resources::Resources {
    onu_ids: &ONU_IDS,
    management_interfaces: &["fttr0"],
    capture_interface: Some("fttr0"),
    downstream_interfaces: &DOWNSTREAM_INTERFACES,
    allocations: &allocations(),
};

#[cfg(feature = "platform-tianyi-tyfza1")]
pub const PANGO_GEN1_RESOURCES: super::resources::Resources = super::resources::Resources {
    onu_ids: &ONU_IDS,
    management_interfaces: &["fttr0"],
    capture_interface: Some("fttr0"),
    downstream_interfaces: &DOWNSTREAM_INTERFACES,
    allocations: &pango_gen1_allocations(),
};

#[cfg(feature = "platform-tianyi-tyfza1")]
pub fn active_resources() -> &'static super::resources::Resources {
    match fpga::active_generation() {
        fpga::FpgaGeneration::PangoGen1 => &PANGO_GEN1_RESOURCES,
        fpga::FpgaGeneration::CaneGen2 | fpga::FpgaGeneration::Umm1001mAsic => &RESOURCES,
    }
}

#[derive(Debug)]
pub struct Tyfza1;

impl PlatformAdapter for Tyfza1 {
    const DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
        id: PlatformId::TianyiTyfza1,
        vendor: "Tianyi",
        model: "TYFZA1",
        device_tree_compatibles: &[
            "tianyi,tyfza1-2p5g",
            "tianyi,tyfza1-4ge",
            "tianyi,tyfza1-2p5g-asic",
            "tianyi,tyfza1-4ge-asic",
        ],
        board_names: &[
            "tianyi,tyfza1-2p5g",
            "tianyi,tyfza1-4ge",
            "tianyi,tyfza1-2p5g-asic",
            "tianyi,tyfza1-4ge-asic",
        ],
        identification: IdentificationStatus::Verified,
        implementation: PlatformImplementation::Runtime,
    };
}

#[cfg(all(test, feature = "platform-tianyi-tyfza1"))]
mod resource_tests {
    use super::*;

    #[test]
    fn cane_fpga_slot_table_matches_hardware_mapping() {
        RESOURCES.validate().unwrap();
        assert_eq!(RESOURCES.onu_ids.len(), 16);
        assert_eq!(RESOURCES.management_interfaces, &["fttr0"]);
        for slot in 0..16u8 {
            let entry = RESOURCES.onu(slot).unwrap();
            assert_eq!(entry.onu_id, slot);
            assert_eq!(entry.alloc_id, 257 + 8 * u16::from(slot));
            assert_eq!(entry.gem_id, 256 + u16::from(slot));
            assert_eq!(entry.interface.unwrap(), format!("fttr{}", slot + 1));
        }
        assert!(RESOURCES.onu(16).is_err());

        PANGO_GEN1_RESOURCES.validate().unwrap();
        assert_eq!(PANGO_GEN1_RESOURCES.onu_ids.len(), 16);
        for slot in 0..16u8 {
            let entry = PANGO_GEN1_RESOURCES.onu(slot).unwrap();
            let expected = 319 - u16::from(slot);
            assert_eq!(entry.onu_id, slot);
            assert_eq!(entry.alloc_id, expected);
            assert_eq!(entry.gem_id, expected);
            assert_eq!(entry.interface.unwrap(), format!("fttr{}", slot + 1));
        }
    }
}
