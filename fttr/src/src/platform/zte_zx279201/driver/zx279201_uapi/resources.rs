// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Static ONU/Alloc/GEM/interface resource table for the own UAPI backend.

use crate::platform::{
    resources::{OnuResources, Resources},
    zte_zx279201::{alloc_id_for, ONU_COUNT, ONU_IDS},
};

const DOWNSTREAM_INTERFACES: [&str; ONU_COUNT] = [
    "fttr1", "fttr2", "fttr3", "fttr4", "fttr5", "fttr6", "fttr7", "fttr8", "fttr9", "fttr10",
    "fttr11", "fttr12", "fttr13", "fttr14", "fttr15", "fttr16",
];

const fn allocations() -> [OnuResources; ONU_COUNT] {
    let mut entries = [OnuResources {
        onu_id: 0,
        alloc_id: 0,
        gem_id: 0,
        interface: None,
    }; ONU_COUNT];
    let mut index = 0;
    while index < entries.len() {
        let alloc = alloc_id_for(index);
        entries[index] = OnuResources {
            onu_id: index as u8,
            alloc_id: alloc,
            gem_id: alloc,
            interface: Some(DOWNSTREAM_INTERFACES[index]),
        };
        index += 1;
    }
    entries
}

pub const RESOURCES: Resources = Resources {
    onu_ids: &ONU_IDS,
    management_interfaces: &[],
    capture_interface: None,
    downstream_interfaces: &DOWNSTREAM_INTERFACES,
    allocations: &allocations(),
};
