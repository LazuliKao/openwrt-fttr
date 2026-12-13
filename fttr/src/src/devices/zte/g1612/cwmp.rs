use crate::cwmp::{
    contract::{Capabilities, Contract, OperationRequirements, Support, WlanContract, TR098_SLOTS},
    vendor::ct,
};

// ZTE ZXHN G1612 China Telecom FTTR sub-gateway contract.
pub const CONTRACT: Contract = Contract {
    id: fttr_core::cwmp_ids::ZTE_G1612,
    vendor: "ct",
    writes_verified: true,
    wlan: WlanContract {
        radio_slots: TR098_SLOTS,
        wpa2_beacon: "11i",
        wpa_wpa2_beacon: "WPAand11i",
        nat_writable_exception: false,
        passphrase_fallback: false,
        radio_enabled: "RadioEnabled",
        advertisement: "BeaconAdvertisementEnabled",
        open_authentication: "None",
        reserved_instances: &[],
    },
    capability_groups: Capabilities {
        wan: Support::Supported,
        wlan: Support::Supported,
        binding: Support::Unsupported,
    },
    requirements: OperationRequirements {
        disable_wan_before_write: false,
        settle_seconds: 0,
    },
    ..ct::BASE
};
