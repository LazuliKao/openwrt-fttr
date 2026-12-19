//! Persisted redacted ownership and pending-transaction state for SmartLink provisioning.

use crate::provisioning::{model::ItemKind, storage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

// Retain the original path so existing ownership and pending transactions survive upgrades.
pub(super) const STATE_DIR: &str = "/etc/fttr/k155-smartlink";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct OwnedSlot {
    pub(super) item_id: String,
    pub(super) radio: u8,
    pub(super) enabled: bool,
    pub(super) standard: String,
    pub(super) beacon_type: String,
    #[serde(default)]
    pub(super) basic_encryption: String,
    #[serde(default)]
    pub(super) basic_auth: String,
    #[serde(default)]
    pub(super) ieee11i_encryption: String,
    #[serde(default)]
    pub(super) ieee11i_auth: String,
    #[serde(default)]
    pub(super) mix_encryption: String,
    #[serde(default)]
    pub(super) mix_auth: String,
    #[serde(default)]
    pub(super) pmf: u32,
    #[serde(default = "default_true")]
    pub(super) ssid_advertised: bool,
    pub(super) ssid_mac: String,
    pub(super) key_mac: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Ownership {
    pub(super) schema_version: u32,
    pub(super) revision: String,
    pub(super) operation_id: u64,
    pub(super) session_generation: u64,
    pub(super) slots: BTreeMap<u32, OwnedSlot>,
    #[serde(default)]
    pub(super) pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pending_tx: Option<PendingTransaction>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ExpectedSlotState {
    pub(super) wlan_index: u32,
    pub(super) item_id: String,
    pub(super) enabled: bool,
    pub(super) standard: String,
    pub(super) beacon_type: String,
    #[serde(default)]
    pub(super) basic_encryption: String,
    #[serde(default)]
    pub(super) basic_auth: String,
    #[serde(default)]
    pub(super) ieee11i_encryption: String,
    #[serde(default)]
    pub(super) ieee11i_auth: String,
    #[serde(default)]
    pub(super) mix_encryption: String,
    #[serde(default)]
    pub(super) mix_auth: String,
    #[serde(default)]
    pub(super) pmf: u32,
    #[serde(default = "default_true")]
    pub(super) ssid_advertised: bool,
    pub(super) ssid_len: usize,
    pub(super) ssid_mac: String,
    pub(super) key_mac: String,
    pub(super) cleanup_disable: bool,
    #[serde(default = "default_true")]
    pub(super) original_key_preserved: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PendingTransaction {
    pub(super) operation_id: u64,
    pub(super) revision: String,
    pub(super) session_generation: u64,
    pub(super) dispatched_at: u64,
    pub(super) sync_code: u32,
    pub(super) expected_slots: Vec<ExpectedSlotState>,
    pub(super) item_meta: BTreeMap<String, (ItemKind, String)>,
    #[serde(default)]
    pub(super) resume_attempts: u32,
    #[serde(default)]
    pub(super) key_only_change: bool,
}

pub(super) fn state_path(device: &crate::provisioning::model::Device) -> String {
    storage::registry_path(STATE_DIR, &device.optical_sn)
}

pub(super) fn load_ownership(path: &str) -> Result<Ownership, String> {
    match storage::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|err| format!("corrupt SmartLink state: {err}"))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Ownership {
            schema_version: 1,
            ..Ownership::default()
        }),
        Err(err) => Err(format!("read SmartLink state: {err}")),
    }
}

pub(super) fn save_ownership(path: &str, ownership: &Ownership) -> Result<(), String> {
    let bytes =
        serde_json::to_vec(ownership).map_err(|err| format!("serialize SmartLink state: {err}"))?;
    storage::write_atomic(path, &bytes, true)
        .map_err(|err| format!("persist SmartLink state: {err}"))
}

pub(super) fn record_owned_slots(owned: &mut Ownership, expected: &[ExpectedSlotState]) {
    for slot in expected {
        if slot.cleanup_disable {
            owned.slots.remove(&slot.wlan_index);
        } else {
            let radio = if slot.wlan_index <= 4 { 2 } else { 5 };
            owned.slots.insert(
                slot.wlan_index,
                OwnedSlot {
                    item_id: slot.item_id.clone(),
                    radio,
                    enabled: slot.enabled,
                    standard: slot.standard.clone(),
                    beacon_type: slot.beacon_type.clone(),
                    basic_encryption: slot.basic_encryption.clone(),
                    basic_auth: slot.basic_auth.clone(),
                    ieee11i_encryption: slot.ieee11i_encryption.clone(),
                    ieee11i_auth: slot.ieee11i_auth.clone(),
                    mix_encryption: slot.mix_encryption.clone(),
                    mix_auth: slot.mix_auth.clone(),
                    pmf: slot.pmf,
                    ssid_advertised: slot.ssid_advertised,
                    ssid_mac: slot.ssid_mac.clone(),
                    key_mac: slot.key_mac.clone(),
                },
            );
        }
    }
}

pub(super) fn wifi_objects_view(slots: &BTreeMap<u32, OwnedSlot>, pending: bool) -> Value {
    json!({
        "owned": slots.keys().copied().collect::<Vec<u32>>(),
        "pending": pending.then_some("smartlink"),
        "pending_instance": Value::Null,
    })
}

pub(super) fn wifi_lifecycle_for_expected(expected: &[ExpectedSlotState]) -> Value {
    let mut lifecycle = serde_json::Map::new();
    for slot in expected {
        if slot.cleanup_disable {
            lifecycle.insert(
                format!("slot_{}", slot.wlan_index),
                json!({
                    "state": crate::provisioning::model::ItemOutcome::Disabled,
                    "original_key_preserved": slot.original_key_preserved,
                }),
            );
        }
    }
    Value::Object(lifecycle)
}

/// Check whether an unresolved SmartLink transaction exists for `optical_sn`.
pub(crate) fn has_recoverable_tx(optical_sn: &str) -> bool {
    load_ownership(&storage::registry_path(STATE_DIR, optical_sn))
        .is_ok_and(|o| o.pending && o.pending_tx.is_some())
}
