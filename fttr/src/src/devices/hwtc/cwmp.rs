use crate::cwmp::{contract::*, vendor::hw};

// Preserve existing HWTC WAN/WLAN behavior. Binding remains unavailable.
pub const CONTRACT: Contract = Contract {
    id: fttr_core::cwmp_ids::HWTC,
    writes_verified: true,
    wlan: WlanContract {
        radio_slots: TR098_SLOTS,
        ..hw::BASE.wlan
    },
    capability_groups: Capabilities {
        wan: Support::Supported,
        wlan: Support::Supported,
        binding: Support::Unverified,
    },
    ..hw::BASE
};

// V152 exposes individual unsignedInt 0/1 switches, not a reference string.
pub const V152_CONTRACT: Contract = Contract {
    id: fttr_core::cwmp_ids::HWTC_V152,
    references: Some(ReferenceEncoding::EndpointFlags {
        lan: &[
            unsigned(connection("X_HW_LANBIND.Lan1Enable")),
            unsigned(connection("X_HW_LANBIND.Lan2Enable")),
            unsigned(connection("X_HW_LANBIND.Lan3Enable")),
            unsigned(connection("X_HW_LANBIND.Lan4Enable")),
        ],
        wlan: &[
            unsigned(connection("X_HW_LANBIND.SSID1Enable")),
            unsigned(connection("X_HW_LANBIND.SSID2Enable")),
            unsigned(connection("X_HW_LANBIND.SSID3Enable")),
            unsigned(connection("X_HW_LANBIND.SSID4Enable")),
            unsigned(connection("X_HW_LANBIND.SSID5Enable")),
            unsigned(connection("X_HW_LANBIND.SSID6Enable")),
            unsigned(connection("X_HW_LANBIND.SSID7Enable")),
            unsigned(connection("X_HW_LANBIND.SSID8Enable")),
        ],
    }),
    wan: WanContract {
        binding: Some(unsigned(connection("X_HW_LANBIND.Lan1Enable"))),
        ..CONTRACT.wan
    },
    capability_groups: Capabilities {
        binding: Support::Supported,
        ..CONTRACT.capability_groups
    },
    ..CONTRACT
};

// K155-11 is a pure bridge FTTR sub-gateway with hardware-bridged SSIDs; no LAN/SSID binding switches.
pub const K155_CONTRACT: Contract = Contract {
    id: fttr_core::cwmp_ids::HWTC_K155,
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
    ..hw::BASE
};
