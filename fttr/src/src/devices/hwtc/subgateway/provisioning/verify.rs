//! SmartLink WLAN inventory collection and readback/recovery comparison helpers.

use super::{
    plan::{build_expected_state, CompiledPlan, DesiredSlot},
    state::{ExpectedSlotState, OwnedSlot},
    CALLER_ID,
};
use crate::{
    provisioning::{model::Device, runtime_store::SecretMacKey},
    smartlink::{
        framing::Address,
        rpc::{
            call_get_all_wlan_basic_cfg, call_get_device_info, extract_ephemeral_wlan_credentials,
            get_wlan_configuration_request, parse_wlan_configuration_with_digests,
            DeviceInfoSummary, EphemeralWlanCredentials, SmartLinkRpc, WlanBasicSummary,
            WlanConfigurationSummary,
        },
    },
};
use std::collections::BTreeMap;

pub(super) struct SlotInventory {
    pub(super) summary: WlanConfigurationSummary,
    pub(super) actual_ssid_mac: Option<String>,
    pub(super) actual_key_mac: Option<String>,
    pub(super) ephemeral: EphemeralWlanCredentials,
}

pub(super) struct WlanInventory {
    pub(super) device_info: DeviceInfoSummary,
    pub(super) basic_cfg: WlanBasicSummary,
    pub(super) slots: BTreeMap<u32, SlotInventory>,
}

impl WlanInventory {
    pub(super) fn slot_status(&self, wlan_index: u32) -> Option<&str> {
        self.basic_cfg
            .entries
            .iter()
            .find(|e| e.wl_inst == Some(wlan_index))
            .and_then(|e| e.status.as_deref())
    }
}

pub(super) fn read_inventory<R: SmartLinkRpc>(
    rpc: &mut R,
    src: Address,
    dst: Address,
    seq: &mut u32,
    mac_key: &SecretMacKey,
) -> Result<WlanInventory, String> {
    let device_info = call_get_device_info(rpc, src, dst, seq, CALLER_ID)?;
    let basic_cfg = call_get_all_wlan_basic_cfg(rpc, src, dst, seq, CALLER_ID)?;

    let mut indices: Vec<u32> = basic_cfg.entries.iter().filter_map(|e| e.wl_inst).collect();
    if indices.is_empty() {
        indices = (1..=basic_cfg.declared_instances.unwrap_or(8).min(16)).collect();
    }

    let mut slots = BTreeMap::new();
    for inst in indices {
        let cfg_req = get_wlan_configuration_request(src, dst, *seq, CALLER_ID, inst)
            .map_err(|e| e.to_string())?;
        *seq += 1;
        let cfg_resp = rpc
            .call(cfg_req, "GetWlanConfiguration")
            .map_err(|e| format!("GetWlanConfiguration({inst}) failed: {e}"))?;
        let ssid_node = format!("slot_{inst}_ssid");
        let key_node = format!("slot_{inst}_key");
        let readback = parse_wlan_configuration_with_digests(
            &cfg_resp,
            |ssid| mac_key.sign(&ssid_node, ssid),
            |key| mac_key.sign(&key_node, key),
        )
        .map_err(|e| format!("invalid GetWlanConfiguration({inst}) response: {e}"))?;
        if readback.summary.return_code != 0 || readback.summary.root_tag.is_empty() {
            return Err(format!(
                "GetWlanConfiguration({inst}) rejected (ret={})",
                readback.summary.return_code
            ));
        }
        let ephemeral = extract_ephemeral_wlan_credentials(&cfg_resp)
            .map_err(|e| format!("invalid GetWlanConfiguration({inst}) credentials: {e}"))?;
        slots.insert(
            inst,
            SlotInventory {
                summary: readback.summary,
                actual_ssid_mac: readback.ssid_digest,
                actual_key_mac: readback.key_digest,
                ephemeral,
            },
        );
    }

    Ok(WlanInventory {
        device_info,
        basic_cfg,
        slots,
    })
}

#[allow(clippy::too_many_arguments)]
fn security_fields_match(
    summary: &WlanConfigurationSummary,
    beacon_type: &str,
    basic_encryption: &str,
    basic_auth: &str,
    ieee11i_encryption: &str,
    ieee11i_auth: &str,
    mix_encryption: &str,
    mix_auth: &str,
) -> bool {
    if summary.beacon_type.as_deref() != Some(beacon_type) {
        return false;
    }
    match beacon_type {
        "Basic" | "None" => {
            summary
                .basic_encryption
                .as_deref()
                .is_none_or(|v| v == basic_encryption)
                && summary
                    .basic_auth
                    .as_deref()
                    .is_none_or(|v| v == basic_auth)
        }
        "11i" | "WPA2" => {
            summary.ieee11i_encryption.as_deref() == Some(ieee11i_encryption)
                && summary.ieee11i_auth.as_deref() == Some(ieee11i_auth)
        }
        "WPAand11i" | "WPA/WPA2" | "WPA3" | "WPA2/WPA3" => {
            summary.mix_encryption.as_deref() == Some(mix_encryption)
                && summary.mix_auth.as_deref() == Some(mix_auth)
        }
        _ => false,
    }
}

fn is_open_beacon(beacon_type: &str) -> bool {
    matches!(beacon_type, "Basic" | "None")
}

#[allow(clippy::too_many_arguments)]
fn readable_active_slot_matches(
    slot: &SlotInventory,
    status: Option<&str>,
    enabled: bool,
    ssid_mac: &str,
    standard: &str,
    beacon_type: &str,
    basic_encryption: &str,
    basic_auth: &str,
    ieee11i_encryption: &str,
    ieee11i_auth: &str,
    mix_encryption: &str,
    mix_auth: &str,
    pmf: u32,
    ssid_advertised: bool,
) -> bool {
    let expected_status = if enabled { "Up" } else { "Disabled" };
    slot.summary.enable == Some(enabled)
        && status == Some(expected_status)
        && slot.actual_ssid_mac.as_deref() == Some(ssid_mac)
        && slot.summary.standard.as_deref() == Some(standard)
        && security_fields_match(
            &slot.summary,
            beacon_type,
            basic_encryption,
            basic_auth,
            ieee11i_encryption,
            ieee11i_auth,
            mix_encryption,
            mix_auth,
        )
        && slot.summary.pmf.is_none_or(|v| v == pmf)
        && slot.summary.used_for_cover == Some(true)
        && (slot.summary.ssid_advertised == Some(ssid_advertised)
            || (ssid_advertised && slot.summary.ssid_advertised.is_none()))
}

fn cleanup_slot_matches(slot: &SlotInventory, status: Option<&str>) -> bool {
    slot.summary.enable == Some(false)
        && status == Some("Disabled")
        && slot.summary.used_for_cover != Some(true)
}

pub(super) fn readable_desired_matches(
    slot: &DesiredSlot<'_>,
    inventory: &WlanInventory,
    mac_key: &SecretMacKey,
) -> bool {
    let Some(actual) = inventory.slots.get(&slot.wlan_index) else {
        return false;
    };
    let status = inventory.slot_status(slot.wlan_index);
    if slot.cleanup_disable {
        return cleanup_slot_matches(actual, status);
    }
    let ssid_mac = mac_key.sign(
        &format!("slot_{}_ssid", slot.wlan_index),
        slot.ssid.as_str(),
    );
    readable_active_slot_matches(
        actual,
        status,
        slot.enable,
        &ssid_mac,
        &slot.standard,
        &slot.beacon_type,
        &slot.basic_encryption,
        &slot.basic_auth,
        &slot.ieee11i_encryption,
        &slot.ieee11i_auth,
        &slot.mix_encryption,
        &slot.mix_auth,
        slot.pmf,
        slot.ssid_advertised,
    )
}

pub(super) fn slot_matches(
    slot: &DesiredSlot<'_>,
    inventory: &WlanInventory,
    owned: Option<&OwnedSlot>,
    mac_key: &SecretMacKey,
) -> bool {
    if !readable_desired_matches(slot, inventory, mac_key) {
        return false;
    }
    if slot.cleanup_disable {
        return true;
    }
    let Some(actual) = inventory.slots.get(&slot.wlan_index) else {
        return false;
    };
    if is_open_beacon(&slot.beacon_type) {
        return !actual.summary.has_key;
    }
    let desired_key_mac = mac_key.sign(&format!("slot_{}_key", slot.wlan_index), slot.key.as_str());
    if let Some(ref actual_key_mac) = actual.actual_key_mac {
        return *actual_key_mac == desired_key_mac;
    }
    // When GetWlanConfiguration omits NewKey (write-only), detect desired key drift
    // from our redacted ownership HMAC so password changes still write.
    owned.is_some_and(|prev| prev.key_mac == desired_key_mac)
}

pub(super) fn expected_matches_inventory(
    expected: &ExpectedSlotState,
    inventory: &WlanInventory,
    allow_write_only: bool,
) -> bool {
    let Some(actual) = inventory.slots.get(&expected.wlan_index) else {
        return false;
    };
    let status = inventory.slot_status(expected.wlan_index);
    if expected.cleanup_disable {
        return cleanup_slot_matches(actual, status);
    }
    if !readable_active_slot_matches(
        actual,
        status,
        expected.enabled,
        &expected.ssid_mac,
        &expected.standard,
        &expected.beacon_type,
        &expected.basic_encryption,
        &expected.basic_auth,
        &expected.ieee11i_encryption,
        &expected.ieee11i_auth,
        &expected.mix_encryption,
        &expected.mix_auth,
        expected.pmf,
        expected.ssid_advertised,
    ) {
        return false;
    }
    if is_open_beacon(&expected.beacon_type) {
        return !actual.summary.has_key;
    }
    match &actual.actual_key_mac {
        Some(actual_key_mac) => *actual_key_mac == expected.key_mac,
        None => allow_write_only,
    }
}

pub(super) fn all_active_keys_verified_from_readback(
    indices: &[u32],
    inventory: &WlanInventory,
) -> bool {
    indices.iter().all(|inst| {
        inventory.slots.get(inst).is_some_and(|s| {
            s.summary.beacon_type.as_deref().is_some_and(is_open_beacon)
                || s.actual_key_mac.is_some()
        })
    })
}

pub(super) fn format_readback_mismatches(
    expected_slots: &[ExpectedSlotState],
    inventory: &WlanInventory,
) -> String {
    let mut parts = Vec::new();
    for slot in expected_slots {
        if expected_matches_inventory(slot, inventory, true) {
            continue;
        }
        let actual = inventory.slots.get(&slot.wlan_index);
        let status = inventory.slot_status(slot.wlan_index);
        parts.push(format!(
            "slot={} status={:?} enable={:?} ssid_match={} std={:?} beacon={:?} enc={:?} auth={:?} mix_enc={:?} mix_auth={:?} pmf={:?} cover={:?} adv={:?}",
            slot.wlan_index,
            status,
            actual.and_then(|s| s.summary.enable),
            actual.and_then(|s| s.actual_ssid_mac.as_deref()) == Some(slot.ssid_mac.as_str()),
            actual.and_then(|s| s.summary.standard.as_deref()),
            actual.and_then(|s| s.summary.beacon_type.as_deref()),
            actual.and_then(|s| s.summary.ieee11i_encryption.as_deref()),
            actual.and_then(|s| s.summary.ieee11i_auth.as_deref()),
            actual.and_then(|s| s.summary.mix_encryption.as_deref()),
            actual.and_then(|s| s.summary.mix_auth.as_deref()),
            actual.and_then(|s| s.summary.pmf),
            actual.and_then(|s| s.summary.used_for_cover),
            actual.and_then(|s| s.summary.ssid_advertised),
        ));
    }
    parts.join("; ")
}

pub(super) fn current_plan_covers_expected<'a>(
    device: &Device,
    plan: &'a CompiledPlan<'a>,
    inventory: &WlanInventory,
    expected: &[ExpectedSlotState],
    mac_key: &SecretMacKey,
) -> Option<Vec<&'a DesiredSlot<'a>>> {
    if !plan.blocked.is_empty() {
        return None;
    }
    let mut matched = Vec::new();
    for exp in expected {
        if exp.cleanup_disable {
            if device.wifi_cleanup != "disable" || device.wifi_preserve.contains(&exp.wlan_index) {
                return None;
            }
            if let Some(slot) = plan
                .desired
                .iter()
                .find(|d| d.wlan_index == exp.wlan_index && d.cleanup_disable)
            {
                matched.push(slot);
            } else if !expected_matches_inventory(exp, inventory, true) {
                return None;
            }
            continue;
        }
        let slot = plan
            .desired
            .iter()
            .find(|d| d.wlan_index == exp.wlan_index && !d.cleanup_disable)?;
        let built = build_expected_state(slot, mac_key);
        if built.ssid_mac != exp.ssid_mac
            || built.key_mac != exp.key_mac
            || built.enabled != exp.enabled
            || built.standard != exp.standard
            || built.beacon_type != exp.beacon_type
            || built.basic_encryption != exp.basic_encryption
            || built.basic_auth != exp.basic_auth
            || built.ieee11i_encryption != exp.ieee11i_encryption
            || built.ieee11i_auth != exp.ieee11i_auth
            || built.mix_encryption != exp.mix_encryption
            || built.mix_auth != exp.mix_auth
            || built.pmf != exp.pmf
            || built.ssid_advertised != exp.ssid_advertised
        {
            return None;
        }
        matched.push(slot);
    }
    Some(matched)
}
