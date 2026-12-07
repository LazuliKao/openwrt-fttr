use crate::cwmp::{contract::*, vendor::cm_mark};

/// This firmware reports zero in OMCI ANI-G (ME 263); the transceiver values
/// are available read-only in the CWMP data model instead.
pub const OPTICAL_RX: &str = "InternetGatewayDevice.WANDevice.1.X_CMCC_GponInterfaceConfig.RXPower";
pub const OPTICAL_TX: &str = "InternetGatewayDevice.WANDevice.1.X_CMCC_GponInterfaceConfig.TXPower";

/// UNP720Z on a China Mobile iHGU data model: WAN names carry the `Mark` suffix.
pub const CONTRACT: Contract = Contract {
    id: "unp720z-cm",
    // Enabled by operator approval for the template sync. The WLAN names and
    // value spellings come from read-only evidence; if a write is not read
    // back, set this back to false and stop.
    writes_verified: true,
    wlan: WlanContract {
        // WLANConfiguration 1..4 are 2.4 GHz (X_CMCC_RFBand=0), 5..8 are 5 GHz (=1).
        radio_slots: Some([[1, 2, 3, 4], [5, 6, 7, 8]]),
        // BeaconType answers `WPA/WPA2` for a mixed SSID and `None` for an open one,
        // i.e. the TR-181 spelling rather than TR-098's `11i` / `WPAand11i`.
        wpa2_beacon: "WPA2",
        wpa_wpa2_beacon: "WPA/WPA2",
        // This firmware has no RadioEnabled / BeaconAdvertisementEnabled.
        radio_enabled: "Enable",
        advertisement: "SSIDAdvertisementEnabled",
        ..TR098_WLAN
    },
    capability_groups: Capabilities {
        // WAN lifecycle writes and LAN/SSID binding are not exercised on this firmware.
        wan: Support::Unverified,
        wlan: Support::Supported,
        binding: Support::Unsupported,
    },
    ..cm_mark::BASE
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cwmp::compiler::compile_wlan;
    use crate::cwmp::path::EndpointMap;
    use crate::provisioning::model::{EndpointRef, ParameterKind, WifiSecurity, WlanIntent};

    const WLAN: &str = "InternetGatewayDevice.LANDevice.1.WLANConfiguration.";

    fn intent(radio: u8) -> WlanIntent {
        WlanIntent {
            endpoint: EndpointRef::Ssid { radio, slot: 1 },
            ssid: "fttr-test".into(),
            enabled: None,
            broadcast: None,
            security: Some(WifiSecurity::Wpa2Psk),
            key: Some(" passphrase ".into()),
        }
    }

    fn endpoints() -> EndpointMap {
        let mut map = EndpointMap::default();
        map.0.insert(
            EndpointRef::Ssid { radio: 2, slot: 1 },
            format!("{}1", WLAN),
        );
        map.0.insert(
            EndpointRef::Ssid { radio: 5, slot: 1 },
            format!("{}5", WLAN),
        );
        map
    }

    fn leaves(parameters: &[crate::provisioning::model::Parameter]) -> Vec<&str> {
        parameters
            .iter()
            .map(|p| p.name.split("WLANConfiguration.").nth(1).unwrap())
            .collect()
    }

    #[test]
    fn wlan_uses_the_names_this_firmware_exposes() {
        let parameters = compile_wlan(&intent(5), &CONTRACT, &endpoints()).unwrap();
        assert_eq!(
            leaves(&parameters),
            [
                "5.SSID",
                "5.Enable",
                "5.BeaconType",
                "5.IEEE11iEncryptionModes",
                "5.IEEE11iAuthenticationMode",
                "5.PreSharedKey.1.KeyPassphrase",
            ]
        );
        assert_eq!(parameters[1].kind, ParameterKind::Boolean);
        assert_eq!(parameters[2].value, "WPA2");
        assert!(parameters[5].secret);
    }

    #[test]
    fn enabled_intent_and_radio_switch_write_the_same_parameter_once() {
        let mut enabled = intent(5);
        enabled.enabled = Some(true);
        let parameters = compile_wlan(&enabled, &CONTRACT, &endpoints()).unwrap();
        assert_eq!(parameters.len(), 6);
        assert_eq!(
            parameters
                .iter()
                .filter(|p| p.name == format!("{}5.Enable", WLAN))
                .count(),
            1
        );
        let mut disabled = intent(5);
        disabled.enabled = Some(false);
        let parameters = compile_wlan(&disabled, &CONTRACT, &endpoints()).unwrap();
        assert_eq!(parameters[1].name, format!("{}5.Enable", WLAN));
        assert_eq!(parameters[1].value, "0");
        assert_eq!(parameters.len(), 6);
    }

    #[test]
    fn advertisement_switch_follows_the_contract_name() {
        let mut broadcast = intent(2);
        broadcast.broadcast = Some(false);
        let parameters = compile_wlan(&broadcast, &CONTRACT, &endpoints()).unwrap();
        assert!(parameters
            .iter()
            .any(|p| p.name == format!("{WLAN}1.SSIDAdvertisementEnabled") && p.value == "0"));
        assert!(!parameters
            .iter()
            .any(|p| p.name.ends_with(".BeaconAdvertisementEnabled")));
        assert!(parameters
            .iter()
            .any(|p| p.name.starts_with(&format!("{WLAN}1."))));
    }

    #[test]
    fn radio_slots_follow_the_observed_band_layout() {
        let slots = CONTRACT.wlan.radio_slots.unwrap();
        assert_eq!(slots, [[1, 2, 3, 4], [5, 6, 7, 8]]);
    }

    #[test]
    fn wan_lifecycle_and_binding_stay_closed() {
        assert_eq!(CONTRACT.vendor, cm_mark::BASE.vendor);
        assert_eq!(CONTRACT.wan.vlan.name, "X_CMCC_VLANIDMark");
        assert_eq!(CONTRACT.wan.priority.name, "X_CMCC_802-1pMark");
        assert_eq!(CONTRACT.wan.vlan.kind, ValueKind::Int);
        assert_eq!(CONTRACT.wan.priority.kind, ValueKind::Int);
        assert!(CONTRACT.wan.binding.is_none());
        assert_eq!(CONTRACT.capability_groups.wan, Support::Unverified);
        assert_eq!(CONTRACT.capability_groups.binding, Support::Unsupported);
    }
}
