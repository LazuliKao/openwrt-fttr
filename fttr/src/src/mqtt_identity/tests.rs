use super::*;
use std::collections::BTreeMap;

fn online() -> BTreeMap<u16, String> {
    BTreeMap::from([(2, "H3CT12345678".into())])
}

fn links() -> BTreeMap<String, String> {
    BTreeMap::from([("02AABBCCDDEE".into(), "H3CT12345678".into())])
}

#[test]
fn report_identity_requires_fresh_unambiguous_optical_mapping() {
    let mut registry = Registry::new("daemon-a".into());
    assert!(!registry.record_verified_report("H3CT12345678", "02AABBCCDDEE", 100));
    registry.observe("02AABBCCDDEE", 100);
    registry.update_topology(online(), Ok(links()), 100);
    assert!(!registry.record_verified_report("H3CT87654321", "02AABBCCDDEE", 100));
    assert!(registry.record_verified_report("H3CT12345678", "02AABBCCDDEE", 100));
    assert_eq!(
        registry.verified_report_candidate("H3CT12345678", 100),
        Some("02AABBCCDDEE")
    );
    assert!(!registry.record_verified_report("H3CT12345678", "02AABBCCDDEE", 161));
    assert_eq!(
        registry.verified_report_candidate("H3CT12345678", 161),
        None
    );
    registry.update_topology(online(), Err("FDB unavailable".into()), 162);
    assert!(!registry.record_verified_report("H3CT12345678", "02AABBCCDDEE", 162));
    assert_eq!(
        registry.verified_report_candidate("H3CT12345678", 162),
        None
    );
}

#[test]
fn mqtt_identity_resolves_without_acs_and_rejects_stale_selection() {
    let mut registry = Registry::new("daemon-a".into());
    registry.observe("02AABBCCDDEE/fttr_data.tar.gz", 100);
    registry.update_topology(online(), Ok(links()), 100);
    let snapshot = registry.snapshots(100).remove(0);
    let selection = Selection {
        optical_sn: "H3CT12345678".into(),
        onu_id: 2,
        binding_generation: snapshot.binding_generation,
    };
    assert_eq!(
        registry.resolve(&selection, 100).unwrap().mqtt_mac,
        "02AABBCCDDEE"
    );
    registry.update_topology(
        BTreeMap::from([(2, "H3CT87654321".into())]),
        Ok(links()),
        101,
    );
    assert!(registry.resolve(&selection, 101).is_err());
}

#[test]
fn mqtt_identity_refuses_ambiguity_expiry_and_clock_regression() {
    let mut registry = Registry::new("daemon-a".into());
    registry.observe("02AABBCCDDEE", 100);
    registry.update_topology(online(), Ok(links()), 100);
    let assert_readiness = |registry: &Registry, time| {
        let rendered = registry
            .snapshots(time)
            .iter()
            .any(|s| s.optical_sn.as_deref() == Some("H3CT12345678") && s.reason == "ready");
        let borrowed = registry
            .automatic_source("H3CT12345678", time)
            .ok()
            .flatten()
            .is_some();
        assert_eq!(borrowed, rendered);
    };
    assert_readiness(&registry, 100);
    assert_readiness(&registry, 160);
    assert_readiness(&registry, 161);
    assert_eq!(registry.snapshots(160)[0].reason, "ready");
    assert_ne!(registry.snapshots(161)[0].reason, "ready");
    registry.observe("02AABBCCDDEF", 100);
    let mut conflicting = links();
    conflicting.insert("02AABBCCDDEF".into(), "H3CT12345678".into());
    registry.update_topology(online(), Ok(conflicting), 100);
    assert_readiness(&registry, 100);
    assert!(registry
        .snapshots(100)
        .iter()
        .all(|s| s.reason == "ambiguous"));
    registry.observe("02AABBCCDDEE", 99);
    assert_readiness(&registry, 99);
    assert!(registry.snapshots(99).iter().all(|s| s.reason != "ready"));
}

#[test]
fn mqtt_identity_reconnect_and_daemon_restart_change_generation() {
    let mut registry = Registry::new("daemon-a".into());
    registry.observe("02AABBCCDDEE", 100);
    registry.update_topology(online(), Ok(links()), 100);
    let old = registry.snapshots(100)[0].binding_generation.clone();
    registry.observe("02AABBCCDDEE", 161);
    registry.update_topology(online(), Ok(links()), 161);
    assert_ne!(registry.snapshots(161)[0].binding_generation, old);
    let mut restarted = Registry::new("daemon-b".into());
    restarted.observe("02AABBCCDDEE", 100);
    restarted.update_topology(online(), Ok(links()), 100);
    assert_ne!(restarted.snapshots(100)[0].binding_generation, old);
}

#[test]
fn mqtt_identity_invalid_topics_never_create_sources() {
    let mut registry = Registry::new("daemon-a".into());
    for topic in [
        "../../escape",
        "02AABBCCDDEE/unknown",
        "0:2AABBCCDDEE",
        "H3CT12345678",
    ] {
        registry.observe(topic, 100);
    }
    assert!(registry.snapshots(100).is_empty());
}

#[test]
fn mqtt_identity_target_switch_never_reuses_the_old_selection() {
    let mut registry = Registry::new("daemon-a".into());
    let mut mapping = links();
    mapping.insert("02AABBCCDDEF".into(), "H3CT12345678".into());
    registry.update_topology(online(), Ok(mapping.clone()), 100);
    registry.observe("02AABBCCDDEE", 100);
    let old = registry.snapshots(100).remove(0);
    let selection = Selection {
        optical_sn: "H3CT12345678".into(),
        onu_id: 2,
        binding_generation: old.binding_generation,
    };
    registry.observe("02AABBCCDDEF", 161);
    registry.update_topology(online(), Ok(mapping), 161);
    assert!(registry.resolve(&selection, 161).is_err());
}

#[test]
fn mqtt_identity_source_limit_preserves_a_bound_target() {
    let mut registry = Registry::new("daemon-a".into());
    registry.update_topology(online(), Ok(links()), 100);
    registry.observe("02AABBCCDDEE", 100);
    for index in 0..64 {
        registry.observe(&format!("02000000{index:04X}"), 100);
    }
    let snapshots = registry.snapshots(100);
    assert_eq!(snapshots.len(), 64);
    assert!(snapshots
        .iter()
        .any(|s| s.mqtt_mac == "02AABBCCDDEE" && s.reason == "ready"));
}

#[test]
fn mqtt_identity_failed_fdb_observation_invalidates_the_binding() {
    let mut registry = Registry::new("daemon-a".into());
    registry.observe("02AABBCCDDEE", 100);
    registry.update_topology(online(), Ok(links()), 100);
    let old = registry.snapshots(100).remove(0);
    registry.update_topology(online(), Err("FDB unavailable".into()), 101);
    let current = registry.snapshots(101).remove(0);
    assert_eq!(current.reason, "unmatched");
    assert_ne!(current.binding_generation, old.binding_generation);
    assert!(current.optical_sn.is_none());
}

#[test]
fn automatic_source_rejects_stale_topology_even_when_mqtt_is_fresh() {
    let mut registry = Registry::new("daemon-a".into());
    registry.update_topology(online(), Ok(links()), 100);
    registry.observe("02AABBCCDDEE", 161);

    let source = registry.automatic_source("H3CT12345678", 161).unwrap();

    assert!(source.is_none());
}

#[test]
fn expired_linked_sources_release_capacity_and_reconnect_gets_a_new_epoch() {
    let mut registry = Registry::new("daemon-a".into());
    let mapping = (0..64)
        .map(|index| (format!("02000000{index:04X}"), "H3CT12345678".into()))
        .collect();
    registry.update_topology(online(), Ok(mapping), 100);
    for index in 0..64 {
        registry.observe(&format!("02000000{index:04X}"), 100);
    }
    let old = registry.snapshots(100)[0].binding_generation.clone();

    registry.observe("020000000000", 161);
    registry.observe("02AABBCCDDEE", 161);
    registry.update_topology(online(), Ok(links()), 161);

    assert_eq!(registry.snapshots(161).len(), 2);
    assert_ne!(registry.snapshots(161)[0].binding_generation, old);
    assert_eq!(
        registry
            .automatic_source("H3CT12345678", 161)
            .unwrap()
            .unwrap()
            .0,
        "02AABBCCDDEE"
    );
}

#[test]
fn many_distinct_sources_keep_a_bound_target_and_reconnect_ambiguity_is_rejected() {
    let mut registry = Registry::new("daemon-a".into());
    registry.update_topology(online(), Ok(links()), 100);
    registry.observe("02AABBCCDDEE", 100);
    for index in 0..4096 {
        registry.observe(&format!("02000000{index:04X}"), 100);
    }
    assert_eq!(registry.snapshots(100).len(), 64);
    assert_eq!(
        registry
            .automatic_source("H3CT12345678", 100)
            .unwrap()
            .unwrap()
            .0,
        "02AABBCCDDEE"
    );

    registry.observe("02AABBCCDDEE", 161);
    registry.observe("02AABBCCDDEF", 161);
    let mut mapping = links();
    mapping.insert("02AABBCCDDEF".into(), "H3CT12345678".into());
    registry.update_topology(online(), Ok(mapping), 161);

    assert!(registry.automatic_source("H3CT12345678", 161).is_err());
}

#[test]
fn automatic_source_requires_one_online_onu() {
    let mut registry = Registry::new("daemon-a".into());
    registry.observe("02AABBCCDDEE", 100);
    registry.update_topology(
        BTreeMap::from([(1, "H3CT12345678".into()), (2, "H3CT12345678".into())]),
        Ok(links()),
        100,
    );

    let source = registry.automatic_source("H3CT12345678", 100).unwrap();

    assert!(source.is_none());
}

#[test]
fn persistent_verified_reports_roundtrip_and_reject_insecure_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "fttr-mqtt-persist-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let snapshot = BTreeMap::from([("H3CT12345678".to_owned(), "1A2B3C4DA111".to_owned())]);
    persist_verified_reports_to(&dir, &snapshot).unwrap();
    let loaded = read_persisted_verified_reports_from(&dir);
    assert_eq!(loaded, snapshot);

    // Seeding into a fresh registry locks out bridged downstream clients immediately
    // without reopening a cold-start onboarding window after reboot.
    let mut reg = Registry::new("after-reboot".into());
    for (serial, mac) in &loaded {
        assert!(reg.seed_verified_report(serial, mac));
    }
    reg.update_topology(
        online(),
        Ok(BTreeMap::from([
            ("1A2B3C4DA111".into(), "H3CT12345678".into()),
            ("021122334455".into(), "H3CT12345678".into()),
        ])),
        500,
    );
    #[cfg(feature = "mqtt")]
    {
        assert_eq!(
            reg.classify_lan_mac("1A2B3C4DA111", 500),
            LanMacAdmission::VerifiedSubOnu {
                serial: "H3CT12345678".into()
            }
        );
        assert!(matches!(
            reg.classify_lan_mac("021122334455", 500),
            LanMacAdmission::Denied(_)
        ));
    }

    // Group/world-readable file must be refused on load.
    let file = dir.join(PERSISTENT_VERIFIED_FILE);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_persisted_verified_reports_from(&dir).is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "mqtt")]
#[test]
fn explicit_non_mqtt_device_policy_overrides_h3ct_prefix() {
    use std::collections::BTreeSet;

    let mut reg = Registry::new("policy-test".into());
    reg.update_topology(online(), Ok(links()), 100);
    reg.set_mqtt_device_policy(BTreeSet::new(), BTreeSet::from(["H3CT12345678".to_owned()]));
    assert!(matches!(
        reg.classify_lan_mac("02AABBCCDDEE", 100),
        LanMacAdmission::Denied(_)
    ));
}

#[cfg(feature = "mqtt")]
#[test]
fn bare_bridge_rejects_mac_bound_to_offline_onu_instead_of_falling_through() {
    let mut reg = Registry::new("bare-bridge-test".into());
    reg.seed_verified_report("H3CT00000001", "02AA00000001");
    // Only ONU B (unbound, MQTT-eligible) is online; no per-ONU FDB links exist.
    reg.update_topology(
        BTreeMap::from([(2, "H3CT00000002".into())]),
        Ok(BTreeMap::new()),
        100,
    );

    // A new unknown MAC can onboard onto the sole unbound online ONU.
    assert_eq!(
        reg.classify_lan_mac("02AA00000002", 100),
        LanMacAdmission::OnboardingCandidate {
            serial: "H3CT00000002".into()
        }
    );
    // A MAC already bound to offline ONU A must be denied, not reassigned to ONU B.
    assert!(matches!(
        reg.classify_lan_mac("02AA00000001", 100),
        LanMacAdmission::Denied(_)
    ));
}
