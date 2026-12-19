use super::plan::{build_expected_state, compile_plan};
use super::state::{save_ownership, state_path, OwnedSlot, Ownership};
use super::verify::{current_plan_covers_expected, SlotInventory, WlanInventory};
use super::*;
use crate::domain::WifiSecurity;
use crate::provisioning::model::{
    ConnectionRequest, EndpointRef, Item, OpenwrtTargets, WlanIntent,
};
use crate::provisioning::storage;
use crate::smartlink::framing::Frame;
use crate::smartlink::rpc::{
    extract_ephemeral_wlan_credentials, parse_wlan_configuration_with_digests,
    test_xml_response_frame_for_action, DeviceInfoSummary, WlanBasicSummary,
};
use crate::smartlink::service::format_mac_key;
use crate::smartlink::session::{AP_WIFI_SERVICE_ID, HG_SERVICE_ID};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{mpsc, Mutex};
use std::thread;

struct MockRpc {
    calls: Vec<String>,
    handler: Box<dyn FnMut(&Frame, &str) -> io::Result<Frame>>,
}

impl SmartLinkRpc for MockRpc {
    fn call(&mut self, req: Frame, action_name: &str) -> io::Result<Frame> {
        self.calls.push(action_name.to_string());
        (self.handler)(&req, action_name)
    }
}

fn make_resp(seq: u32, action: &str, xml: &str, ret_code: i32) -> Frame {
    test_xml_response_frame_for_action(seq, action, ret_code, xml)
}

fn test_device(ssid: &str, key: &str) -> Device {
    Device {
        id: "k155_test".into(),
        optical_sn: "HWTC0000CAFE".into(),
        cwmp_id: "pending:HWTC0000CAFE".into(),
        omci_adapter: "hwtc".into(),
        bootstrap_adapter: "none".into(),
        provisioning_adapter: crate::adapters::provisioning::K155_SMARTLINK.into(),
        openwrt: OpenwrtTargets::default(),
        resolved_contract: None,
        connection_request: ConnectionRequest::default(),
        items: vec![Item {
            id: "k155_test__wifi__main_2g".into(),
            kind: ItemKind::Ssid,
            service_type: String::new(),
            guard: None,
            blocked: None,
            wan_ref: None,
            auto_instance: None,
            parameters: Vec::new(),
            wan_intent: None,
            wlan_intent: Some(WlanIntent {
                endpoint: EndpointRef::Ssid { radio: 2, slot: 1 },
                ssid: ssid.into(),
                enabled: Some(true),
                broadcast: Some(true),
                security: Some(WifiSecurity::Wpa2Psk),
                key: Some(key.into()),
            }),
            binding_intent: None,
        }],
        wifi_cleanup: "preserve".into(),
        wifi_cleanup_reserved: false,
        wifi_preserve: BTreeSet::new(),
    }
}

fn basic_cfg_xml(enabled1: bool) -> String {
    let status1 = if enabled1 { "Up" } else { "Disabled" };
    format!(
        "<GetAllWlanBasicCfg><AllWlanBasicPara NumberOfInstances=\"2\"><AllWlanBasicParaInstance1 Ssid=\"X\" Status=\"{status1}\" WlInst=\"1\"/><AllWlanBasicParaInstance2 Ssid=\"Y\" Status=\"Disabled\" WlInst=\"5\"/></AllWlanBasicPara></GetAllWlanBasicCfg>"
    )
}

fn full_wlan_cfg_xml(
    ssid: &str,
    key: Option<&str>,
    enable: bool,
    used_cover: bool,
    enc: &str,
    pmf: u32,
    adv: bool,
) -> String {
    let key_tag = key
        .map(|k| format!("<NewKey>{k}</NewKey>"))
        .unwrap_or_default();
    format!(
        "<GetWlanConfiguration><NewSSID>{ssid}</NewSSID>{key_tag}<NewEnable>{}</NewEnable><NewUsedForCover>{}</NewUsedForCover><NewStandard>11ax</NewStandard><NewBeaconType>11i</NewBeaconType><NewIEEE11iEncryptionModes>{enc}</NewIEEE11iEncryptionModes><NewIEEE11iAuthenticationMode>PSKAuthentication</NewIEEE11iAuthenticationMode><NewPmf>{pmf}</NewPmf><NewSSIDAdvertisementEnabled>{}</NewSSIDAdvertisementEnabled></GetWlanConfiguration>",
        u8::from(enable),
        u8::from(used_cover),
        u8::from(adv),
    )
}

#[test]
fn full_lifecycle_plan_apply_readback_and_recovery_work_without_leaking_secrets() {
    let src = Address {
        device: 1,
        service: HG_SERVICE_ID,
    };
    let dst = Address {
        device: 7,
        service: AP_WIFI_SERVICE_ID,
    };
    let mut dev = test_device("SecretLabSsid", "SecretPass123");
    dev.optical_sn = "HWTC0000CAF1".into();
    let _ = storage::remove_registry(&state_path(&dev));

    let mut committed = false;
    let mut rpc = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| {
            assert_eq!(req.header.destination.service, AP_WIFI_SERVICE_ID);
            match action {
                "GetDeviceInfo" => Ok(make_resp(
                    req.header.sequence,
                    action,
                    "<GetDeviceInfo><NewNetworkSyncCode>5</NewNetworkSyncCode></GetDeviceInfo>",
                    0,
                )),
                "GetAllWlanBasicCfg" => Ok(make_resp(
                    req.header.sequence,
                    action,
                    &basic_cfg_xml(committed),
                    0,
                )),
                "GetWlanConfiguration" => {
                    let (ssid, key) = if committed {
                        ("SecretLabSsid", Some("SecretPass123"))
                    } else {
                        ("OtherLabSsids", Some("OldPass999"))
                    };
                    Ok(make_resp(
                        req.header.sequence,
                        action,
                        &full_wlan_cfg_xml(
                            ssid,
                            key,
                            committed,
                            committed,
                            "AESEncryption",
                            0,
                            true,
                        ),
                        0,
                    ))
                }
                "Start" | "SetWlanBaseConfiguration" => Ok(make_resp(
                    req.header.sequence,
                    action,
                    &format!("<{action}><NewErrorCode>0</NewErrorCode></{action}>"),
                    0,
                )),
                "Commit" => {
                    committed = true;
                    Ok(make_resp(
                        req.header.sequence,
                        action,
                        "<Commit><NewErrorCode>0</NewErrorCode></Commit>",
                        0,
                    ))
                }
                other => panic!("unexpected RPC: {other}"),
            }
        }),
    };

    // 1. Plan-only reports Drift even when pre-existing SSID had identical byte length (13 chars).
    let plan = run_with_rpc(&dev, "rev1", false, 10, 1, src, dst, &mut rpc).unwrap();
    assert_eq!(plan["readback_verified"], false);
    assert_eq!(plan["items"][0]["state"], "drift");
    assert!(!plan.to_string().contains("SecretLabSsid"));
    assert!(!plan.to_string().contains("SecretPass123"));
    assert!(!rpc.calls.iter().any(|c| c == "Commit"));

    // 2. Apply writes, commits, verifies post-commit readback, and persists redacted ownership.
    rpc.calls.clear();
    let applied = run_with_rpc(&dev, "rev1", true, 11, 1, src, dst, &mut rpc).unwrap();
    assert_eq!(applied["readback_verified"], true);
    assert_eq!(applied["secret_readback"], "verified");
    assert_eq!(applied["items"][0]["state"], "verified");
    assert!(!applied.to_string().contains("SecretLabSsid"));
    assert!(!applied.to_string().contains("SecretPass123"));
    assert!(rpc.calls.contains(&"Start".to_string()));
    assert!(rpc.calls.contains(&"SetWlanBaseConfiguration".to_string()));
    assert!(rpc.calls.contains(&"Commit".to_string()));

    // 3. Re-running with same config converges without writing.
    rpc.calls.clear();
    let noop = run_with_rpc(&dev, "rev1", true, 12, 1, src, dst, &mut rpc).unwrap();
    assert_eq!(noop["readback_verified"], true);
    assert_eq!(noop["items"][0]["state"], "verified");
    assert!(!rpc.calls.iter().any(|c| c == "Start" || c == "Commit"));

    // 4. Same-length external SSID drift triggers Drift + write instead of false convergence.
    let mut tampered = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>5</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => Ok(make_resp(
                req.header.sequence,
                action,
                &basic_cfg_xml(true),
                0,
            )),
            "GetWlanConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &full_wlan_cfg_xml(
                    "XecretLabSsid", // exact same length = 13, different SSID!
                    Some("SecretPass123"),
                    true,
                    true,
                    "AESEncryption",
                    0,
                    true,
                ),
                0,
            )),
            other => panic!("unexpected RPC in drift plan: {other}"),
        }),
    };
    let drift_plan = run_with_rpc(&dev, "rev1", false, 13, 1, src, dst, &mut tampered).unwrap();
    assert_eq!(drift_plan["items"][0]["state"], "drift");
    assert_eq!(drift_plan["readback_verified"], false);

    // 5. Write-only plan (omitted NewKey) truthfully reports accepted_unverified on dry-run.
    let mut wo_rpc = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>5</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => Ok(make_resp(
                req.header.sequence,
                action,
                &basic_cfg_xml(true),
                0,
            )),
            "GetWlanConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &full_wlan_cfg_xml("SecretLabSsid", None, true, true, "AESEncryption", 0, true),
                0,
            )),
            other => panic!("unexpected {other}"),
        }),
    };
    let wo_plan = run_with_rpc(&dev, "rev1", false, 14, 1, src, dst, &mut wo_rpc).unwrap();
    assert_eq!(wo_plan["items"][0]["state"], "accepted_unverified");
    assert_eq!(wo_plan["secret_readback"], "write_only_unverified");
    assert_eq!(wo_plan["readback_verified"], false);

    // 6. Commit timeout creates durable PendingTransaction; observe + recover settle it when readback matches.
    let mut dev2 = test_device("SecretLabSsid2", "SecretPass456");
    dev2.optical_sn = dev.optical_sn.clone();
    let mut commit_timed_out = false;
    let mut rpc_timeout = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>6</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => Ok(make_resp(
                req.header.sequence,
                action,
                &basic_cfg_xml(commit_timed_out),
                0,
            )),
            "GetWlanConfiguration" => {
                let (ssid_val, key_val) = if commit_timed_out {
                    ("SecretLabSsid2", "SecretPass456")
                } else {
                    ("SecretLabSsid", "SecretPass123")
                };
                Ok(make_resp(
                    req.header.sequence,
                    action,
                    &full_wlan_cfg_xml(
                        ssid_val,
                        Some(key_val),
                        true,
                        true,
                        "AESEncryption",
                        0,
                        true,
                    ),
                    0,
                ))
            }
            "Start" | "SetWlanBaseConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &format!("<{action}><NewErrorCode>0</NewErrorCode></{action}>"),
                0,
            )),
            "Commit" => {
                commit_timed_out = true;
                Err(io::Error::new(io::ErrorKind::TimedOut, "commit timeout"))
            }
            other => panic!("unexpected RPC: {other}"),
        }),
    };
    let err = run_with_rpc(&dev2, "rev2", true, 15, 1, src, dst, &mut rpc_timeout).unwrap_err();
    assert!(err.uncertain);

    // Refusing new write while pending exists
    let err_pending =
        run_with_rpc(&dev2, "rev2", true, 16, 1, src, dst, &mut rpc_timeout).unwrap_err();
    assert!(err_pending.uncertain);

    let obs = observe_with_rpc(&dev2, src, dst, &mut rpc_timeout).unwrap();
    assert_eq!(obs["comparison"], "match");
    assert!(!obs.to_string().contains("SecretLabSsid2"));

    let rec = recover_with_rpc(&dev2, false, &mut rpc_timeout, src, dst).unwrap();
    assert_eq!(rec["settled"], true);
    assert_eq!(rec["recovery_outcome"], "resumed_settled");
    let _ = storage::remove_registry(&state_path(&dev2));
}

#[test]
fn rollback_failure_preserves_pending_and_recovery_converges_up_to_retry_cap() {
    let src = Address {
        device: 1,
        service: HG_SERVICE_ID,
    };
    let dst = Address {
        device: 7,
        service: AP_WIFI_SERVICE_ID,
    };
    let mut dev = test_device("RecoverNet", "RecoverPass123");
    dev.optical_sn = "HWTC0000CAF3".into();
    let _ = storage::remove_registry(&state_path(&dev));

    // 1. Set fails AND Rollback fails -> must leave pending=true and return Failure::uncertain
    let mut rpc_rb_fail = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| {
            match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>1</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => {
                Ok(make_resp(req.header.sequence, action, &basic_cfg_xml(false), 0))
            }
            "GetWlanConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &full_wlan_cfg_xml(
                    "OldNet",
                    Some("OldPass123"),
                    false,
                    false,
                    "AESEncryption",
                    0,
                    true,
                ),
                0,
            )),
            "Start" => Ok(make_resp(
                req.header.sequence,
                action,
                "<Start><NewErrorCode>0</NewErrorCode></Start>",
                0,
            )),
            "SetWlanBaseConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                "<SetWlanBaseConfiguration><NewErrorCode>9</NewErrorCode></SetWlanBaseConfiguration>",
                0,
            )),
            "Rollback" => Ok(make_resp(
                req.header.sequence,
                action,
                "<Rollback><NewErrorCode>4</NewErrorCode></Rollback>",
                0,
            )),
            other => panic!("unexpected {other}"),
        }
        }),
    };
    let err = run_with_rpc(&dev, "rev1", true, 1, 1, src, dst, &mut rpc_rb_fail).unwrap_err();
    assert!(err.uncertain);
    assert!(has_recoverable_tx(&dev.optical_sn));

    // 2. recover_with_rpc(apply=true) replays & converges if uncommitted on device.
    let mut recovered_on_device = false;
    let mut rpc_rec = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>2</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => Ok(make_resp(
                req.header.sequence,
                action,
                &basic_cfg_xml(recovered_on_device),
                0,
            )),
            "GetWlanConfiguration" => {
                let (ssid, key) = if recovered_on_device {
                    ("RecoverNet", "RecoverPass123")
                } else {
                    ("OldNet", "OldPass123")
                };
                Ok(make_resp(
                    req.header.sequence,
                    action,
                    &full_wlan_cfg_xml(
                        ssid,
                        Some(key),
                        recovered_on_device,
                        recovered_on_device,
                        "AESEncryption",
                        0,
                        true,
                    ),
                    0,
                ))
            }
            "Rollback" | "Start" | "SetWlanBaseConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &format!("<{action}><NewErrorCode>0</NewErrorCode></{action}>"),
                0,
            )),
            "Commit" => {
                recovered_on_device = true;
                Ok(make_resp(
                    req.header.sequence,
                    action,
                    "<Commit><NewErrorCode>0</NewErrorCode></Commit>",
                    0,
                ))
            }
            other => panic!("unexpected {other}"),
        }),
    };
    let settled = recover_with_rpc(&dev, true, &mut rpc_rec, src, dst).unwrap();
    assert_eq!(settled["settled"], true);
    assert_eq!(settled["write_performed"], true);
    assert_eq!(settled["readback_verified"], true);
    assert!(!has_recoverable_tx(&dev.optical_sn));

    // 3. Repeated failed recovery hits MAX_RECOVERY_ATTEMPTS -> manual_required.
    let mut dev3 = test_device("CapNet", "CapPass12345");
    dev3.optical_sn = "HWTC0000CAF4".into();
    let _ = storage::remove_registry(&state_path(&dev3));
    let _ = run_with_rpc(
        &dev3,
        "rev_cap",
        true,
        3,
        1,
        src,
        dst,
        &mut MockRpc {
            calls: Vec::new(),
            handler: Box::new(move |req, action| match action {
                "GetDeviceInfo" => Ok(make_resp(
                    req.header.sequence,
                    action,
                    "<GetDeviceInfo><NewNetworkSyncCode>1</NewNetworkSyncCode></GetDeviceInfo>",
                    0,
                )),
                "GetAllWlanBasicCfg" => Ok(make_resp(
                    req.header.sequence,
                    action,
                    &basic_cfg_xml(false),
                    0,
                )),
                "GetWlanConfiguration" => Ok(make_resp(
                    req.header.sequence,
                    action,
                    &full_wlan_cfg_xml(
                        "OldNet",
                        Some("OldPass123"),
                        false,
                        false,
                        "AESEncryption",
                        0,
                        true,
                    ),
                    0,
                )),
                "Start" | "SetWlanBaseConfiguration" => Ok(make_resp(
                    req.header.sequence,
                    action,
                    &format!("<{action}><NewErrorCode>0</NewErrorCode></{action}>"),
                    0,
                )),
                "Commit" => Err(io::Error::new(io::ErrorKind::TimedOut, "timeout")),
                other => panic!("unexpected {other}"),
            }),
        },
    )
    .unwrap_err();
    let mut always_fail_rec = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>1</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => Ok(make_resp(
                req.header.sequence,
                action,
                &basic_cfg_xml(false),
                0,
            )),
            "GetWlanConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &full_wlan_cfg_xml(
                    "OldNet",
                    Some("OldPass123"),
                    false,
                    false,
                    "AESEncryption",
                    0,
                    true,
                ),
                0,
            )),
            "Rollback" | "Start" | "SetWlanBaseConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &format!("<{action}><NewErrorCode>0</NewErrorCode></{action}>"),
                0,
            )),
            "Commit" => Err(io::Error::new(io::ErrorKind::TimedOut, "still down")),
            other => panic!("unexpected {other}"),
        }),
    };
    for attempt in 1..=MAX_RECOVERY_ATTEMPTS {
        let res = recover_with_rpc(&dev3, true, &mut always_fail_rec, src, dst).unwrap();
        assert_eq!(res["settled"], false);
        if attempt < MAX_RECOVERY_ATTEMPTS {
            assert_eq!(res["recovery_state"], "retry_scheduled");
        } else {
            assert_eq!(res["recovery_outcome"], "manual_required");
        }
    }
    let capped = recover_with_rpc(&dev3, true, &mut always_fail_rec, src, dst).unwrap();
    assert_eq!(capped["recovery_outcome"], "manual_required");
    let _ = storage::remove_registry(&state_path(&dev));
    let _ = storage::remove_registry(&state_path(&dev3));
}

#[test]
fn cleanup_disable_preserves_readable_attributes_and_unverified_security_fails_closed() {
    let src = Address {
        device: 1,
        service: HG_SERVICE_ID,
    };
    let dst = Address {
        device: 7,
        service: AP_WIFI_SERVICE_ID,
    };
    let mut dev = test_device("MainNet", "MainPass123");
    dev.optical_sn = "HWTC0000CAF5".into();
    let path = state_path(&dev);
    let _ = storage::remove_registry(&path);

    // Seed ownership with previously owned slot 2 (now removed from device.items) + wifi_cleanup=disable
    dev.wifi_cleanup = "disable".into();
    let mac_key = SecretMacKey::load_or_create().unwrap();
    let owned = Ownership {
        schema_version: 1,
        revision: "r0".into(),
        operation_id: 1,
        session_generation: 1,
        slots: BTreeMap::from([(
            2,
            OwnedSlot {
                item_id: "old_slot2".into(),
                radio: 2,
                enabled: true,
                standard: "11n".into(),
                beacon_type: "WPAand11i".into(),
                basic_encryption: "None".into(),
                basic_auth: "None".into(),
                ieee11i_encryption: "AESEncryption".into(),
                ieee11i_auth: "PSKAuthentication".into(),
                mix_encryption: "TKIPandAESEncryption".into(),
                mix_auth: "PSKAuthentication".into(),
                pmf: 1,
                ssid_advertised: true,
                ssid_mac: mac_key.sign("slot_2_ssid", "OldGuest2"),
                key_mac: mac_key.sign("slot_2_key", "OldGuestPass"),
            },
        )]),
        pending: false,
        pending_tx: None,
    };
    save_ownership(&path, &owned).unwrap();

    let captured_set_xml = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_ref = captured_set_xml.clone();
    let mut slot1_up = false;
    let mut slot2_up = true;
    let mut rpc = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>9</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => {
                let s1 = if slot1_up { "Up" } else { "Disabled" };
                let s2 = if slot2_up { "Up" } else { "Disabled" };
                Ok(make_resp(
                    req.header.sequence,
                    action,
                    &format!(
                        "<GetAllWlanBasicCfg><AllWlanBasicPara NumberOfInstances=\"2\"><AllWlanBasicParaInstance1 Ssid=\"X\" Status=\"{s1}\" WlInst=\"1\"/><AllWlanBasicParaInstance2 Ssid=\"Y\" Status=\"{s2}\" WlInst=\"2\"/></AllWlanBasicPara></GetAllWlanBasicCfg>"
                    ),
                    0,
                ))
            }
            "GetWlanConfiguration" => {
                let xml = String::from_utf8_lossy(&req.payload[28..]).into_owned();
                if xml.contains(">2<") {
                    Ok(make_resp(
                        req.header.sequence,
                        action,
                        &format!(
                            "<GetWlanConfiguration><NewSSID>OldGuest2</NewSSID><NewEnable>{}</NewEnable><NewUsedForCover>{}</NewUsedForCover><NewStandard>11n</NewStandard><NewBeaconType>WPAand11i</NewBeaconType><NewIEEE11iEncryptionModes>TKIPandAESEncryption</NewIEEE11iEncryptionModes><NewIEEE11iAuthenticationMode>PSKAuthentication</NewIEEE11iAuthenticationMode><NewPmf>1</NewPmf></GetWlanConfiguration>",
                            u8::from(slot2_up),
                            u8::from(slot2_up),
                        ),
                        0,
                    ))
                } else {
                    Ok(make_resp(
                        req.header.sequence,
                        action,
                        &full_wlan_cfg_xml(
                            if slot1_up { "MainNet" } else { "Unused" },
                            if slot1_up { Some("MainPass123") } else { None },
                            slot1_up,
                            slot1_up,
                            "AESEncryption",
                            0,
                            true,
                        ),
                        0,
                    ))
                }
            }
            "SetWlanBaseConfiguration" => {
                let xml = String::from_utf8_lossy(&req.payload[28..]).into_owned();
                captured_ref.lock().unwrap().push(xml);
                Ok(make_resp(
                    req.header.sequence,
                    action,
                    "<SetWlanBaseConfiguration><NewErrorCode>0</NewErrorCode></SetWlanBaseConfiguration>",
                    0,
                ))
            }
            "Start" => Ok(make_resp(
                req.header.sequence,
                action,
                "<Start><NewErrorCode>0</NewErrorCode></Start>",
                0,
            )),
            "Commit" => {
                slot1_up = true;
                slot2_up = false;
                Ok(make_resp(
                    req.header.sequence,
                    action,
                    "<Commit><NewErrorCode>0</NewErrorCode></Commit>",
                    0,
                ))
            }
            other => panic!("unexpected {other}"),
        }),
    };

    let applied = run_with_rpc(&dev, "rev1", true, 5, 1, src, dst, &mut rpc).unwrap();
    assert_eq!(applied["readback_verified"], true);
    assert_eq!(applied["wifi_lifecycle"]["slot_2"]["state"], "disabled");
    assert_eq!(
        applied["wifi_lifecycle"]["slot_2"]["original_key_preserved"],
        false
    );

    let sets = captured_set_xml.lock().unwrap();
    let disable_xml = sets
        .iter()
        .find(|s| s.contains("<NewWlanConfigurationIndex>2</NewWlanConfigurationIndex>"))
        .unwrap();
    assert!(disable_xml.contains("<NewSSID>OldGuest2</NewSSID>"));
    assert!(disable_xml.contains("<NewEnable>0</NewEnable>"));
    assert!(disable_xml.contains("<NewStandard>11n</NewStandard>"));
    assert!(disable_xml.contains("<NewBeaconType>WPAand11i</NewBeaconType>"));
    assert!(!disable_xml.contains("<NewKey></NewKey>"));

    // Missing security mode must still fail closed.
    let mut missing_sec = dev.clone();
    missing_sec.items[0].wlan_intent.as_mut().unwrap().security = None;
    let mut read_only = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>1</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => Ok(make_resp(
                req.header.sequence,
                action,
                &basic_cfg_xml(false),
                0,
            )),
            "GetWlanConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &full_wlan_cfg_xml("X", None, false, false, "AESEncryption", 0, true),
                0,
            )),
            other => panic!("unexpected write RPC: {other}"),
        }),
    };
    let blocked_sec =
        run_with_rpc(&missing_sec, "r", true, 6, 1, src, dst, &mut read_only).unwrap();
    assert_eq!(blocked_sec["readback_verified"], false);
    assert_eq!(blocked_sec["items"][0]["state"], "blocked");
    let _ = storage::remove_registry(&path);
}

#[test]
fn supports_all_wifi_security_modes_and_hidden_ssid() {
    let src = Address {
        device: 1,
        service: HG_SERVICE_ID,
    };
    let dst = Address {
        device: 2,
        service: AP_WIFI_SERVICE_ID,
    };
    let mut dev = test_device("Sec2G", "SaePass123");
    dev.optical_sn = "HWTC0000CAF7".into();
    let path = state_path(&dev);
    let _ = storage::remove_registry(&path);

    dev.items[0].wlan_intent = Some(WlanIntent {
        endpoint: EndpointRef::Ssid { radio: 2, slot: 1 },
        ssid: "Sec2G".into(),
        enabled: Some(true),
        broadcast: Some(false),
        security: Some(WifiSecurity::Wpa3Sae),
        key: Some("SaePass123".into()),
    });
    let mut item5 = dev.items[0].clone();
    item5.id = "w5".into();
    item5.wlan_intent = Some(WlanIntent {
        endpoint: EndpointRef::Ssid { radio: 5, slot: 1 },
        ssid: "Open5G".into(),
        enabled: Some(true),
        broadcast: Some(true),
        security: Some(WifiSecurity::None),
        key: None,
    });
    dev.items.push(item5);

    let state = std::sync::Arc::new(Mutex::new((false, false)));
    let st_ref = state.clone();
    let captured = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let cap_ref = captured.clone();
    let mut rpc = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>3</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => {
                let (s1, s5) = *st_ref.lock().unwrap();
                let xml = format!(
                    "<GetAllWlanBasicCfg><AllWlanBasicPara NumberOfInstances=\"2\"><AllWlanBasicParaInstance1 Ssid=\"Sec2G\" Status=\"{}\" WlInst=\"1\"/><AllWlanBasicParaInstance2 Ssid=\"Open5G\" Status=\"{}\" WlInst=\"5\"/></AllWlanBasicPara></GetAllWlanBasicCfg>",
                    if s1 { "Up" } else { "Disabled" },
                    if s5 { "Up" } else { "Disabled" }
                );
                Ok(make_resp(req.header.sequence, action, &xml, 0))
            }
            "GetWlanConfiguration" => {
                let xml_req = std::str::from_utf8(&req.payload[28..]).unwrap_or("");
                let (s1, s5) = *st_ref.lock().unwrap();
                if xml_req.contains(">1<") {
                    let xml = if s1 {
                        "<GetWlanConfiguration><NewSSID>Sec2G</NewSSID><NewEnable>1</NewEnable><NewUsedForCover>1</NewUsedForCover><NewStandard>11ax</NewStandard><NewBeaconType>WPA3</NewBeaconType><NewMixEncryptionModes>AESEncryption</NewMixEncryptionModes><NewMixAuthenticationMode>SAEAuthentication</NewMixAuthenticationMode><NewPmf>2</NewPmf><NewSSIDAdvertisementEnabled>0</NewSSIDAdvertisementEnabled><NewKey>SaePass123</NewKey></GetWlanConfiguration>"
                    } else {
                        "<GetWlanConfiguration><NewSSID>Old1</NewSSID><NewEnable>0</NewEnable><NewUsedForCover>0</NewUsedForCover><NewStandard>11ax</NewStandard><NewBeaconType>Basic</NewBeaconType><NewSSIDAdvertisementEnabled>1</NewSSIDAdvertisementEnabled></GetWlanConfiguration>"
                    };
                    Ok(make_resp(req.header.sequence, action, xml, 0))
                } else {
                    let xml = if s5 {
                        "<GetWlanConfiguration><NewSSID>Open5G</NewSSID><NewEnable>1</NewEnable><NewUsedForCover>1</NewUsedForCover><NewStandard>11ax</NewStandard><NewBeaconType>Basic</NewBeaconType><NewBasicEncryptionModes>None</NewBasicEncryptionModes><NewBasicAuthenticationMode>None</NewBasicAuthenticationMode><NewPmf>0</NewPmf><NewSSIDAdvertisementEnabled>1</NewSSIDAdvertisementEnabled></GetWlanConfiguration>"
                    } else {
                        "<GetWlanConfiguration><NewSSID>Old5</NewSSID><NewEnable>0</NewEnable><NewUsedForCover>0</NewUsedForCover><NewStandard>11ax</NewStandard><NewBeaconType>Basic</NewBeaconType><NewSSIDAdvertisementEnabled>1</NewSSIDAdvertisementEnabled></GetWlanConfiguration>"
                    };
                    Ok(make_resp(req.header.sequence, action, xml, 0))
                }
            }
            "SetWlanBaseConfiguration" | "SetWlanAdvancedConfiguration" => {
                let s = std::str::from_utf8(&req.payload[28..])
                    .unwrap_or("")
                    .to_string();
                cap_ref.lock().unwrap().push(s);
                Ok(make_resp(
                    req.header.sequence,
                    action,
                    &format!("<{action}><NewErrorCode>0</NewErrorCode></{action}>"),
                    0,
                ))
            }
            "Start" => Ok(make_resp(
                req.header.sequence,
                action,
                "<Start><NewErrorCode>0</NewErrorCode></Start>",
                0,
            )),
            "Commit" => {
                *st_ref.lock().unwrap() = (true, true);
                Ok(make_resp(
                    req.header.sequence,
                    action,
                    "<Commit><NewErrorCode>0</NewErrorCode></Commit>",
                    0,
                ))
            }
            other => panic!("unexpected RPC: {other}"),
        }),
    };

    let out = run_with_rpc(&dev, "r-all", true, 10, 1, src, dst, &mut rpc).unwrap();
    assert_eq!(out["readback_verified"], true);
    assert_eq!(out["items"][0]["state"], "verified");
    assert_eq!(out["items"][1]["state"], "verified");
    let calls = captured.lock().unwrap();
    assert!(calls
        .iter()
        .any(|c| c.contains("<NewBeaconType>WPA3</NewBeaconType>")
            && c.contains(
                "<NewMixAuthenticationMode>SAEAuthentication</NewMixAuthenticationMode>"
            )
            && c.contains("<NewPmf>2</NewPmf>")));
    assert!(calls
        .iter()
        .any(|c| c.contains("<SetWlanAdvancedConfiguration>")
            && c.contains("<NewWlanConfigurationIndex>1</NewWlanConfigurationIndex>")
            && c.contains("<NewSSIDAdvertisementEnabled>0</NewSSIDAdvertisementEnabled>")));
    assert!(calls
        .iter()
        .any(|c| c.contains("<NewBeaconType>Basic</NewBeaconType>")
            && c.contains("<NewBasicEncryptionModes>None</NewBasicEncryptionModes>")
            && c.contains("<NewKey></NewKey>")));
    let _ = storage::remove_registry(&path);
}

#[test]
fn registry_optical_topology_drives_provisioning_run_end_to_end() {
    let reg = crate::smartlink::service::SmartLinkRegistry::new();
    let peer_mac = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x09];
    let hg_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    let mac_key = format_mac_key(&peer_mac);
    let sn = "HWTC0000CAF9";

    let (tx, rx) = mpsc::sync_channel(8);
    reg.register_online(mac_key.clone(), peer_mac, hg_mac, tx);
    let now = now_secs();
    reg.update_topology(
        BTreeSet::from([sn.into()]),
        Ok(BTreeMap::from([(mac_key, sn.into())])),
        now,
    );

    let mut client = RegistryRpcClient::bind_optical(reg, sn, now).unwrap();
    let worker = thread::spawn(move || {
        let mut committed = false;
        while let Ok(req) = rx.recv() {
            assert_eq!(req.frame.header.destination.service, AP_WIFI_SERVICE_ID);
            let resp = match req.action.as_str() {
                "GetDeviceInfo" => make_resp(
                    req.frame.header.sequence,
                    "GetDeviceInfo",
                    "<GetDeviceInfo><NewNetworkSyncCode>3</NewNetworkSyncCode></GetDeviceInfo>",
                    0,
                ),
                "GetAllWlanBasicCfg" => make_resp(
                    req.frame.header.sequence,
                    "GetAllWlanBasicCfg",
                    &basic_cfg_xml(committed),
                    0,
                ),
                "GetWlanConfiguration" => {
                    let (ssid, key) = if committed {
                        ("RegNet", Some("RegPass123"))
                    } else {
                        ("OldRegNet", Some("OldPass123"))
                    };
                    make_resp(
                        req.frame.header.sequence,
                        "GetWlanConfiguration",
                        &full_wlan_cfg_xml(
                            ssid,
                            key,
                            committed,
                            committed,
                            "AESEncryption",
                            0,
                            true,
                        ),
                        0,
                    )
                }
                "Start" | "SetWlanBaseConfiguration" => make_resp(
                    req.frame.header.sequence,
                    &req.action,
                    &format!(
                        "<{}><NewErrorCode>0</NewErrorCode></{}>",
                        req.action, req.action
                    ),
                    0,
                ),
                "Commit" => {
                    committed = true;
                    make_resp(
                        req.frame.header.sequence,
                        "Commit",
                        "<Commit><NewErrorCode>0</NewErrorCode></Commit>",
                        0,
                    )
                }
                other => panic!("unexpected action {other}"),
            };
            let _ = req.reply.send(Ok(resp));
        }
    });

    let mut dev = test_device("RegNet", "RegPass123");
    dev.optical_sn = sn.into();
    let _ = storage::remove_registry(&state_path(&dev));
    let src = client.src;
    let dst = client.dst;
    let out = run_with_rpc(
        &dev,
        "rev_reg",
        true,
        99,
        client.generation(),
        src,
        dst,
        &mut client,
    )
    .unwrap();
    drop(client);
    worker.join().unwrap();
    assert_eq!(out["readback_verified"], true);
    assert_eq!(out["secret_readback"], "verified");
    assert_eq!(out["items"][0]["state"], "verified");
    let _ = storage::remove_registry(&state_path(&dev));
}

#[test]
fn wan_items_and_unsupported_cleanup_fail_closed() {
    let src = Address {
        device: 1,
        service: HG_SERVICE_ID,
    };
    let dst = Address {
        device: 7,
        service: AP_WIFI_SERVICE_ID,
    };
    let mut dev = test_device("TestNet", "TestPass123");
    dev.optical_sn = "HWTC0000CAF2".into();
    let _ = storage::remove_registry(&state_path(&dev));
    dev.items.push(Item {
        id: "wan1".into(),
        kind: ItemKind::DeviceService,
        service_type: "internet".into(),
        guard: None,
        blocked: None,
        wan_ref: None,
        auto_instance: None,
        parameters: Vec::new(),
        wan_intent: None,
        wlan_intent: None,
        binding_intent: None,
    });

    let mut rpc = MockRpc {
        calls: Vec::new(),
        handler: Box::new(move |req, action| match action {
            "GetDeviceInfo" => Ok(make_resp(
                req.header.sequence,
                action,
                "<GetDeviceInfo><NewNetworkSyncCode>1</NewNetworkSyncCode></GetDeviceInfo>",
                0,
            )),
            "GetAllWlanBasicCfg" => Ok(make_resp(
                req.header.sequence,
                action,
                &basic_cfg_xml(false),
                0,
            )),
            "GetWlanConfiguration" => Ok(make_resp(
                req.header.sequence,
                action,
                &full_wlan_cfg_xml("X", None, false, false, "AESEncryption", 0, true),
                0,
            )),
            other => panic!("unexpected write RPC: {other}"),
        }),
    };

    let out = run_with_rpc(&dev, "rev1", true, 1, 1, src, dst, &mut rpc).unwrap();
    assert_eq!(out["readback_verified"], false);
    assert!(out["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["state"] == "blocked"));
    assert!(!rpc.calls.iter().any(|c| c == "Start" || c == "Commit"));
}

#[test]
fn current_plan_covers_expected_rejects_hidden_ssid_and_security_submode_drift() {
    let mac_key = SecretMacKey::load_or_create().unwrap();
    let cfg_frame = make_resp(
        1,
        "GetWlanConfiguration",
        &full_wlan_cfg_xml("Old", None, false, false, "AESEncryption", 0, true),
        0,
    );
    let readback = parse_wlan_configuration_with_digests(
        &cfg_frame,
        |s| mac_key.sign("slot_1_ssid", s),
        |k| mac_key.sign("slot_1_key", k),
    )
    .unwrap();
    let inventory = WlanInventory {
        device_info: DeviceInfoSummary {
            return_code: 0,
            reply_size: 0,
            root_tag: String::new(),
            leaf_tags: Vec::new(),
            sync_code: Some(1),
            non_wifi_sync_code: None,
            protocol_version: None,
            uptime: None,
            update_cert_cap: None,
            wifi_bands: None,
            standard_capability: None,
            has_serial_number: false,
            has_lan_mac: false,
        },
        basic_cfg: WlanBasicSummary {
            return_code: 0,
            reply_size: 0,
            root_tag: String::new(),
            declared_instances: Some(2),
            entries: Vec::new(),
            tag_paths: Vec::new(),
        },
        slots: BTreeMap::from([(
            1,
            SlotInventory {
                summary: readback.summary,
                actual_ssid_mac: readback.ssid_digest,
                actual_key_mac: readback.key_digest,
                ephemeral: extract_ephemeral_wlan_credentials(&cfg_frame).unwrap(),
            },
        )]),
    };
    let mut owned = Ownership::default();

    // 1. Hidden SSID flip (`broadcast: true` -> `false`) must not match pending tx.
    let mut dev_pub = test_device("Net1", "Pass12345");
    let plan_pub = compile_plan(&dev_pub, &inventory, &owned);
    let exp_pub: Vec<_> = plan_pub
        .desired
        .iter()
        .map(|s| build_expected_state(s, &mac_key))
        .collect();
    assert!(
        current_plan_covers_expected(&dev_pub, &plan_pub, &inventory, &exp_pub, &mac_key).is_some()
    );

    dev_pub.items[0].wlan_intent.as_mut().unwrap().broadcast = Some(false);
    let plan_hidden = compile_plan(&dev_pub, &inventory, &owned);
    assert!(
        current_plan_covers_expected(&dev_pub, &plan_hidden, &inventory, &exp_pub, &mac_key)
            .is_none()
    );

    // 2. WPA-PSK/WPA2-PSK vs WPA2-PSK (differs in mix_encryption/mix_auth; identical ieee11i_*, beacon_type="WPAand11i" vs "11i")
    //    and Basic/WPA2 mixed vs Open (`basic_encryption`/`basic_auth` check).
    let mut dev_mixed = test_device("Net2", "Pass12345");
    dev_mixed.items[0].wlan_intent.as_mut().unwrap().security = Some(WifiSecurity::WpaPskWpa2Psk);
    let plan_mixed = compile_plan(&dev_mixed, &inventory, &owned);
    let exp_mixed: Vec<_> = plan_mixed
        .desired
        .iter()
        .map(|s| build_expected_state(s, &mac_key))
        .collect();
    let mut exp_modified_mix = exp_mixed.clone();
    exp_modified_mix[0].mix_encryption = "TKIPEncryption".into();
    assert!(current_plan_covers_expected(
        &dev_mixed,
        &plan_mixed,
        &inventory,
        &exp_modified_mix,
        &mac_key
    )
    .is_none());

    let mut dev_open = test_device("OpenNet", "");
    {
        let intent = dev_open.items[0].wlan_intent.as_mut().unwrap();
        intent.security = Some(WifiSecurity::None);
        intent.key = None;
    }
    owned.slots.clear();
    let plan_open = compile_plan(&dev_open, &inventory, &owned);
    let mut exp_open_modified: Vec<_> = plan_open
        .desired
        .iter()
        .map(|s| build_expected_state(s, &mac_key))
        .collect();
    exp_open_modified[0].basic_auth = "SharedAuthentication".into();
    assert!(current_plan_covers_expected(
        &dev_open,
        &plan_open,
        &inventory,
        &exp_open_modified,
        &mac_key
    )
    .is_none());
}
