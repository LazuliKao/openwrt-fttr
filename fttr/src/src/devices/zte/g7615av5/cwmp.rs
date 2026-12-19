use crate::cwmp::{contract::*, vendor::cm_mark};

/// ZTE ZXHN G7615AV5, China Mobile FTTR main gateway (SpecVersion `FTTR_A_2.4.0`).
///
/// Read on hardware on 2026-12-13 with GetParameterNames/GetParameterValues:
/// every WAN connection carries a writable `X_CMCC_ServiceList` string plus
/// writable `xsd:int` `X_CMCC_VLANIDMark` / `X_CMCC_802-1pMark`, and each
/// `WLANConfiguration` exposes `RadioEnabled` / `BeaconAdvertisementEnabled`
/// with TR-181 `BeaconType` spellings (`WPA2`, `WPA/WPA2`, `WPA3`, `None`).
pub const CONTRACT: Contract = Contract {
    id: fttr_core::cwmp_ids::ZTE_G7615AV5,
    vendor: "cm",
    // Verified on hardware on 2026-12-13: SSID, beacon, key and a new
    // OTHER/VLAN 1093 connection were written and read back.
    writes_verified: true,
    supported_services: &["INTERNET", "OTHER"],
    // The WAN connection carries a comma-separated list of full LAN/SSID paths
    // in X_CMCC_LanInterface (verified by reading back a value saved in the
    // device web UI: LANEthernetInterfaceConfig.3,WLANConfiguration.3,7).
    references: Some(ReferenceEncoding::FullPathsComma),
    wan: WanContract {
        service: services(connection("X_CMCC_ServiceList")),
        vlan: signed(connection("X_CMCC_VLANIDMark")),
        // Enable is written by the activation step, like every other CM
        // contract; declaring it here would duplicate the activation value.
        enabled: None,
        priority: signed(connection("X_CMCC_802-1pMark")),
        binding: Some(reference(connection("X_CMCC_LanInterface"))),
        cloud_cpe: None,
    },
    wlan: WlanContract {
        // Observed on hardware: X_CMCC_RFBand=0 on WLANConfiguration 1..4 and 1
        // on 5. Instances 2 and 4 are CMCC's mesh GUIDE-LINK and QLINK SSIDs;
        // they are reserved. The remaining slots use 1, 3 and 5, and further
        // slots map to instances created with AddObject (verified on hardware:
        // AddObject returned instance 6). This keeps all eight slots usable
        // without ever overwriting a vendor-owned SSID.
        radio_slots: Some([
            [Some(1), Some(3), Some(6), Some(7)],
            [Some(5), Some(8), None, None],
        ]),
        // This firmware rejects "None" here; an open SSID reports OpenSystem.
        security: TR181_OPEN_SYSTEM_SECURITY,
        // 2 is CMCC's mesh GUIDE-LINK and 4 its QLINK SSID; both belong to the
        // vendor feature set, not to business provisioning.
        reserved_instances: &[2, 4],
        ..TR181_WLAN
    },
    capability_groups: Capabilities {
        wan: Support::Supported,
        wlan: Support::Supported,
        binding: Support::Supported,
    },
    requirements: OperationRequirements {
        explicit_owned_wan: false,
        // The management TR069 connection and the business connections share
        // WANConnectionDevice.1; never disable the device as a whole.
        disable_wan_before_write: false,
        settle_seconds: 0,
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
            enabled: Some(true),
            broadcast: None,
            security: Some(WifiSecurity::Wpa2Psk),
            key: Some("passphrase".into()),
        }
    }

    fn endpoints(instance: u32) -> EndpointMap {
        let mut map = EndpointMap::default();
        map.0.insert(
            EndpointRef::Ssid { radio: 2, slot: 1 },
            format!("{WLAN}{instance}"),
        );
        map
    }

    #[test]
    fn wan_uses_the_mark_suffixed_fields_this_firmware_reports() {
        assert_eq!(CONTRACT.wan.service.name, "X_CMCC_ServiceList");
        assert_eq!(CONTRACT.wan.vlan.name, "X_CMCC_VLANIDMark");
        assert_eq!(CONTRACT.wan.vlan.kind, ValueKind::Int);
        assert_eq!(CONTRACT.wan.priority.name, "X_CMCC_802-1pMark");
        assert_eq!(CONTRACT.wan.priority.kind, ValueKind::Int);
        // Enable belongs to the activation step, not to the WAN plan.
        assert!(CONTRACT.wan.enabled.is_none());
    }

    #[test]
    fn wifi_switches_and_beacon_spellings_match_the_data_model() {
        assert_eq!(CONTRACT.wlan.radio_enabled, "RadioEnabled");
        assert_eq!(CONTRACT.wlan.advertisement, "BeaconAdvertisementEnabled");
        let beacon = |mode| {
            CONTRACT
                .wlan
                .security
                .iter()
                .find(|s| s.mode == mode)
                .map(|s| s.beacon)
        };
        assert_eq!(beacon(WifiSecurity::Wpa2Psk), Some("WPA2"));
        assert_eq!(beacon(WifiSecurity::WpaPskWpa2Psk), Some("WPA/WPA2"));
        let parameters = compile_wlan(&intent(2), &CONTRACT, &endpoints(1)).unwrap();
        assert!(parameters
            .iter()
            .any(|p| p.name == format!("{WLAN}1.BeaconType") && p.value == "WPA2"));
        assert!(
            parameters
                .iter()
                .any(|p| p.name == format!("{WLAN}1.RadioEnabled")
                    && p.kind == ParameterKind::Boolean)
        );
    }

    #[test]
    fn only_the_primary_and_guest_ssids_are_exposed() {
        let slots = CONTRACT.wlan.radio_slots.unwrap();
        assert_eq!(slots[0], [Some(1), Some(3), Some(6), Some(7)]);
        assert_eq!(slots[1], [Some(5), Some(8), None, None]);
        // Mesh GUIDE-LINK (2) and QLINK (4) stay with the firmware.
        assert_eq!(CONTRACT.wlan.reserved_instances, &[2, 4]);
    }

    #[test]
    fn open_ssid_uses_the_authentication_spelling_this_firmware_accepts() {
        let mut open = intent(2);
        open.security = Some(WifiSecurity::None);
        open.key = None;
        let parameters = compile_wlan(&open, &CONTRACT, &endpoints(3)).unwrap();
        let value = |name: &str| {
            parameters
                .iter()
                .find(|p| p.name == format!("{WLAN}3.{name}"))
                .map(|p| p.value.as_str())
        };
        assert_eq!(value("BeaconType"), Some("None"));
        assert_eq!(value("BasicEncryptionModes"), Some("None"));
        assert_eq!(value("BasicAuthenticationMode"), Some("OpenSystem"));
    }

    #[test]
    fn binding_writes_full_endpoint_paths() {
        use crate::cwmp::compiler::compile_binding;
        use crate::cwmp::path::{ConnectionKind, WanObjects};
        use crate::provisioning::model::BindingIntent;

        let mut map = EndpointMap::default();
        map.0.insert(
            EndpointRef::Lan(3),
            "InternetGatewayDevice.LANDevice.1.LANEthernetInterfaceConfig.3".into(),
        );
        map.0
            .insert(EndpointRef::Ssid { radio: 2, slot: 2 }, format!("{WLAN}3"));
        let intent = BindingIntent {
            endpoints: vec![EndpointRef::Lan(3), EndpointRef::Ssid { radio: 2, slot: 2 }],
        };
        let objects = WanObjects {
            parent: 3,
            connection: 1,
            kind: ConnectionKind::Ip,
        };
        let plan = compile_binding(&intent, &CONTRACT, &objects, &map).unwrap();
        assert_eq!(plan.parameters.len(), 1);
        assert!(plan.parameters[0]
            .name
            .ends_with("WANConnectionDevice.3.WANIPConnection.1.X_CMCC_LanInterface"));
        assert_eq!(
            plan.parameters[0].value,
            "InternetGatewayDevice.LANDevice.1.LANEthernetInterfaceConfig.3,InternetGatewayDevice.LANDevice.1.WLANConfiguration.3"
        );
    }

    #[test]
    fn wan_and_binding_are_writable() {
        assert!(CONTRACT.writes_verified);
        assert_eq!(CONTRACT.capability_groups.wan, Support::Supported);
        assert_eq!(CONTRACT.capability_groups.wlan, Support::Supported);
        assert_eq!(CONTRACT.capability_groups.binding, Support::Supported);
        assert_eq!(CONTRACT.wan.binding.unwrap().name, "X_CMCC_LanInterface");
        assert!(!CONTRACT.requirements.disable_wan_before_write);
    }
}
