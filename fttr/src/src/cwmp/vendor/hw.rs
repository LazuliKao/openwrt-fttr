use super::super::contract::*;

pub const BASE: Contract = Contract {
    supported_services: &["INTERNET", "OTHER", "VOIP"],
    id: fttr_core::cwmp_ids::VENDOR_HW,
    vendor: "hw",
    writes_verified: false,
    capability_groups: UNVERIFIED,
    references: None,
    requirements: OperationRequirements {
        explicit_owned_wan: false,
        disable_wan_before_write: true,
        settle_seconds: 0,
    },
    service_encoding: None,
    wan: WanContract {
        service: services(connection("X_HW_SERVICELIST")),
        vlan: unsigned(connection("X_HW_VLAN")),
        enabled: None,
        priority: unsigned(connection("X_HW_PRI")),
        binding: None,
        cloud_cpe: None,
    },
    wlan: TR098_WLAN,
};
