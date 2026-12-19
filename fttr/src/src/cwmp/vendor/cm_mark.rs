use super::super::contract::*;

// Candidate only: these names were read on hardware, writes were not exercised.
// Observed on a UMZQ UNP720Z (SpecVersion iHGU_2.4.0): every WANIPConnection and
// WANPPPConnection exposes a writable string X_CMCC_ServiceList and writable
// xsd:int X_CMCC_VLANIDMark / X_CMCC_802-1pMark. Other CMCC firmwares name the
// last two without the "Mark" suffix, which is why this is a separate candidate.
pub const BASE: Contract = Contract {
    supported_services: &["INTERNET", "OTHER"],
    id: fttr_core::cwmp_ids::VENDOR_CM_MARK,
    vendor: "cm",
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
        service: services(connection("X_CMCC_ServiceList")),
        vlan: signed(connection("X_CMCC_VLANIDMark")),
        enabled: None,
        priority: signed(connection("X_CMCC_802-1pMark")),
        binding: None,
        cloud_cpe: None,
    },
    wlan: TR098_WLAN,
};
