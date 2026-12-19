use crate::cwmp::{
    contract::{Capabilities, Contract, OperationRequirements, Support, TR098_WLAN},
    vendor::ct,
};

// ZTE ZXHN G1612 China Telecom FTTR sub-gateway contract.
pub const CONTRACT: Contract = Contract {
    id: fttr_core::cwmp_ids::ZTE_G1612,
    vendor: "ct",
    writes_verified: true,
    wlan: TR098_WLAN,
    capability_groups: Capabilities {
        wan: Support::Supported,
        wlan: Support::Supported,
        binding: Support::Unsupported,
    },
    requirements: OperationRequirements {
        explicit_owned_wan: false,
        disable_wan_before_write: false,
        settle_seconds: 0,
    },
    ..ct::BASE
};
