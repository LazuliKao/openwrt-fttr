// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Static ONU/Alloc/GEM resource table for the ZWRT native backend.
//!
//! The validated Alloc/GEM mapping is shared with the own UAPI backend. ZWRT
//! control-plane slots intentionally have no per-ONU Linux interface; the
//! aggregate business path exposes the single `fttr0` host port.

use crate::platform::{
    resources::{OnuResources, Resources},
    zte_zx279201::{alloc_id_for, ONU_COUNT, ONU_IDS},
};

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
            interface: None,
        };
        index += 1;
    }
    entries
}

pub const RESOURCES: Resources = Resources {
    onu_ids: &ONU_IDS,
    management_interfaces: &[],
    capture_interface: None,
    downstream_interfaces: &["fttr0"],
    allocations: &allocations(),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zwrt_table_keeps_validated_mapping_without_per_onu_interfaces() {
        RESOURCES.validate().unwrap();
        assert_eq!(RESOURCES.downstream_interfaces, &["fttr0"]);
        assert!(RESOURCES.capture_interface.is_none());
        for id in 0..ONU_COUNT as u8 {
            let entry = RESOURCES.onu(id).unwrap();
            assert_eq!(entry.alloc_id, 0x0100 + u16::from(id));
            assert_eq!(entry.gem_id, 0x0100 + u16::from(id));
            assert_eq!(entry.interface, None);
        }
    }
}
