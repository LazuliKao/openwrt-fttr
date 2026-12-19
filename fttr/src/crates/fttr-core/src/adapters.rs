//! Declarative adapter capabilities shared by local clients and the daemon.
use fttr_api::AdapterCapability;

pub fn omci() -> Vec<AdapterCapability> {
    let mut entries = vec![
        AdapterCapability {
            id: "auto",
            name: "Auto",
        },
        AdapterCapability {
            id: "generic",
            name: "Generic G.988 Bridge",
        },
    ];
    for (enabled, id, name) in [
        (cfg!(feature = "device-hl202"), "hl202", "H3C HL202"),
        (cfg!(feature = "device-hwtc"), "hwtc", "Huawei HWTC"),
        (cfg!(feature = "device-star"), "star", "STAR SG631"),
        (cfg!(feature = "device-zte"), "zte", "ZTE G1612 / F650A"),
        (cfg!(feature = "device-scty"), "scty", "SCTY TY-FS803G"),
        (cfg!(feature = "device-fiberhome"), "fiberhome", "FiberHome"),
        (
            cfg!(feature = "device-realtek"),
            "realtek",
            "Realtek TYFCA1",
        ),
        (cfg!(feature = "device-umzq"), "umzq", "UMZQ UNP720Z"),
    ] {
        if enabled {
            entries.push(AdapterCapability { id, name });
        }
    }
    entries
}

pub fn bootstrap() -> Vec<AdapterCapability> {
    let mut entries = vec![AdapterCapability {
        id: "none",
        name: "No ACS bootstrap",
    }];
    if cfg!(feature = "acs") {
        entries.extend([
            AdapterCapability {
                id: "manual-acs",
                name: "Manual ACS settings",
            },
            AdapterCapability {
                id: "omci-acs",
                name: "Standard OMCI ACS association",
            },
        ]);
        if cfg!(all(feature = "device-hl202", feature = "mqtt")) {
            entries.push(AdapterCapability {
                id: "hl202-mqtt-acs",
                name: "HL202 MQTT management WAN + ACS",
            });
        }
    }
    entries
}

pub const OPENWRT_OMCI: &str = "openwrt-omci";
pub const HL202_MQTT: &str = "hl202-mqtt";
pub const HWTC_SMARTLINK: &str = "hwtc-smartlink";
pub fn is_hwtc_smartlink(id: &str) -> bool {
    id == HWTC_SMARTLINK
}

pub fn provisioning() -> Vec<AdapterCapability> {
    let mut entries = vec![
        AdapterCapability {
            id: "none",
            name: "No business provisioning",
        },
        AdapterCapability {
            id: OPENWRT_OMCI,
            name: "OpenWrt private OMCI",
        },
    ];
    if cfg!(all(feature = "device-hl202", feature = "mqtt")) {
        entries.push(AdapterCapability {
            id: HL202_MQTT,
            name: "HL202 MQTT direct",
        });
    }
    if cfg!(all(feature = "device-hwtc", feature = "smartlink")) {
        entries.push(AdapterCapability {
            id: HWTC_SMARTLINK,
            name: "HWTC sub-gateway SmartLink (WLAN)",
        });
    }
    if cfg!(feature = "acs") {
        entries.extend(
            crate::cwmp_ids::available()
                .into_iter()
                .map(|id| AdapterCapability {
                    id,
                    name: crate::cwmp_ids::display_name(id),
                }),
        );
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_features_gate_the_expected_entries() {
        let omci = omci();
        assert_eq!(omci[0].id, "auto");
        assert_eq!(omci[1].id, "generic");
        for (id, enabled) in [
            ("hl202", cfg!(feature = "device-hl202")),
            ("hwtc", cfg!(feature = "device-hwtc")),
            ("star", cfg!(feature = "device-star")),
            ("zte", cfg!(feature = "device-zte")),
            ("scty", cfg!(feature = "device-scty")),
            ("fiberhome", cfg!(feature = "device-fiberhome")),
            ("realtek", cfg!(feature = "device-realtek")),
            ("umzq", cfg!(feature = "device-umzq")),
        ] {
            assert_eq!(omci.iter().any(|entry| entry.id == id), enabled, "{id}");
        }
        let bootstrap = bootstrap();
        assert_eq!(bootstrap[0].id, "none");
        for id in ["manual-acs", "omci-acs"] {
            assert_eq!(
                bootstrap.iter().any(|entry| entry.id == id),
                cfg!(feature = "acs")
            );
        }
        assert_eq!(
            bootstrap.iter().any(|entry| entry.id == "hl202-mqtt-acs"),
            cfg!(all(
                feature = "acs",
                feature = "device-hl202",
                feature = "mqtt"
            ))
        );
        let provisioning = provisioning();
        assert!(is_hwtc_smartlink(HWTC_SMARTLINK));
        assert_eq!(
            provisioning.iter().any(|entry| entry.id == HWTC_SMARTLINK),
            cfg!(all(feature = "device-hwtc", feature = "smartlink"))
        );
        assert!(!is_hwtc_smartlink("k155-smartlink"));
        assert!(!is_hwtc_smartlink("other-smartlink"));
    }
}
