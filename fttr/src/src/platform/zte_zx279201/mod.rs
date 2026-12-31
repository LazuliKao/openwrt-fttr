// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

use super::adapter::{PlatformAdapter, PlatformDescriptor, PlatformId};

mod backend;
#[cfg(feature = "platform-zte-zx279201")]
pub(crate) mod diagnostics;
pub mod driver;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub mod fpp;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
mod health;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub use driver::optics as optical;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
mod profile;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub(crate) mod runtime;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub mod state;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
mod status;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
mod ubus;

pub const ONU_COUNT: usize = 16;

pub(crate) const ONU_IDS: [u8; ONU_COUNT] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

pub(crate) const fn alloc_id_for(index: usize) -> u16 {
    fpp::GPON_ALLOC_ID_DATA_BASE + index as u16
}

#[derive(Debug)]
pub struct ZteZx279201;

pub(super) fn resolve() -> Result<&'static ZteZx279201, super::runtime::SelectionError> {
    driver::selected().map(|_| &ZteZx279201).map_err(|_| {
        super::runtime::SelectionError::DriverSelectionAmbiguous(PlatformId::ZteZx279201)
    })
}

impl PlatformAdapter for ZteZx279201 {
    const DESCRIPTOR: PlatformDescriptor = PlatformId::ZteZx279201.descriptor();
}

#[cfg(all(
    test,
    feature = "platform-zte-zx279201",
    not(feature = "platform-zte-zx279201-zwrt")
))]
mod resource_tests {
    use super::*;

    #[test]
    fn uapi_resource_table_matches_live_allocations() {
        let resources = driver::selected().unwrap().resources;
        resources.validate().unwrap();
        assert_eq!(resources.onu_ids.len(), 16);
        for id in 0..16u8 {
            let entry = resources.onu(id).unwrap();
            assert_eq!(entry.onu_id, id);
            assert_eq!(entry.alloc_id, 0x0100 + u16::from(id));
            assert_eq!(entry.gem_id, 0x0100 + u16::from(id));
            assert_eq!(entry.interface.unwrap(), format!("fttr{}", id + 1));
        }
        assert!(resources.onu(16).is_err());
    }
}

#[cfg(all(
    test,
    feature = "platform-zte-zx279201-zwrt",
    not(feature = "platform-zte-zx279201")
))]
mod zwrt_resource_tests {
    use super::*;

    #[test]
    fn zwrt_resource_table_has_no_per_onu_interfaces() {
        let resources = driver::selected().unwrap().resources;
        resources.validate().unwrap();
        assert_eq!(resources.onu_ids.len(), 16);
        assert_eq!(resources.downstream_interfaces, &["fttr0"]);
        for id in 0..16u8 {
            let entry = resources.onu(id).unwrap();
            assert_eq!(entry.alloc_id, 0x0100 + u16::from(id));
            assert_eq!(entry.gem_id, 0x0100 + u16::from(id));
            assert_eq!(entry.interface, None);
        }
    }
}

#[cfg(all(
    test,
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
mod dual_backend_resource_tests {
    use super::*;

    #[test]
    fn both_backends_keep_distinct_resource_policies() {
        assert!(driver::selected().is_err());
        driver::zx279201_uapi::resources::RESOURCES
            .validate()
            .unwrap();
        driver::zwrt::resources::RESOURCES.validate().unwrap();
        assert_eq!(
            driver::zx279201_uapi::resources::RESOURCES.interface(0),
            Some("fttr1")
        );
        assert_eq!(driver::zwrt::resources::RESOURCES.interface(0), None);
    }
}
