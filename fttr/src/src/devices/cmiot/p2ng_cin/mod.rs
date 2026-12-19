use crate::cwmp::{
    contract::{
        connection, tagged_only, unsigned, Capabilities, Contract, OperationRequirements, Support,
        WanContract, WlanContract,
    },
    vendor::cm,
};

// Live discovery established the unsigned Mark fields and tagged mode on this
// family. Other VLAN modes and the LAN binding encoding remain unverified.
pub(crate) const CONTRACT: Contract = Contract {
    id: fttr_core::cwmp_ids::CMIOT_P2NG_CIN,
    supported_services: &["OTHER"],
    capability_groups: Capabilities {
        wan: Support::Supported,
        wlan: Support::Unsupported,
        binding: Support::Unverified,
    },
    requirements: OperationRequirements {
        explicit_owned_wan: true,
        ..cm::BASE.requirements
    },
    wan: WanContract {
        enabled: Some(tagged_only(connection("X_CMCC_VLANMode"), 2)),
        vlan: unsigned(connection("X_CMCC_VLANIDMark")),
        priority: unsigned(connection("X_CMCC_802-1pMark")),
        ..cm::BASE.wan
    },
    wlan: WlanContract {
        // The observed firmware reports zero WLAN instances; no slot mapping.
        radio_slots: None,
        security: &[],
        ..cm::BASE.wlan
    },
    ..cm::BASE
};
