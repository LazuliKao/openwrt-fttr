//! HWTC sub-gateway SmartLink WLAN provisioning adapter (`Backend::Command`).
//!
//! Shares controller admission, authorization (`omci_auth::serial_epoch`),
//! redacted ownership/pending transaction persistence, and post-commit readback
//! semantics with `hl202-mqtt` and `openwrt-omci`, using the SmartLink WLAN
//! behavior verified on K155-11 (`ItemKind::Ssid` -> instances `1..=4` on 2.4GHz and
//! `5..=8` on 5GHz, `WifiSecurity` modes `none` / `wpa-psk/wpa2-psk` / `wpa2-psk` /
//! `wpa3-sae` / `wpa2-psk/wpa3-sae`, plus hidden SSID via `SetWlanAdvancedConfiguration`).
//! Other models require the same instance layout and parameter semantics. Unverified
//! modes, WAN/port-binding items, and missing readbacks fail closed.

mod plan;
mod state;
#[cfg(test)]
mod tests;
mod verify;

use crate::{
    net_util::now_secs,
    provisioning::{
        command::Failure,
        model::{Device, ItemKind, ItemOutcome},
        runtime_store::SecretMacKey,
    },
    smartlink::{
        framing::Address,
        service::{global_registry, RegistryRpcClient},
        session::{
            execute_wlan_batch_transaction_with_advanced, rollback_transaction_request,
            BatchTransactionOutcome, SmartLinkRpc, WlanBatchUpdate,
        },
    },
};
use plan::{
    active_item_map, build_expected_state, compile_plan, item_result, unresolved_items, DesiredSlot,
};
use serde_json::{json, Value};
use state::{
    load_ownership, record_owned_slots, save_ownership, state_path, wifi_lifecycle_for_expected,
    wifi_objects_view, ExpectedSlotState, Ownership, PendingTransaction,
};
use verify::{
    all_active_keys_verified_from_readback, current_plan_covers_expected,
    expected_matches_inventory, format_readback_mismatches, read_inventory,
    readable_desired_matches, slot_matches,
};

pub(crate) use plan::SMARTLINK_WLAN_MODES;
pub(crate) use state::has_recoverable_tx;

const CALLER_ID: u32 = 1;
const SOURCE_CODE: u32 = 758;
const MAX_RECOVERY_ATTEMPTS: u32 = 3;

fn handle_batch_outcome(
    path: &str,
    owned: &mut Ownership,
    outcome: BatchTransactionOutcome,
) -> Result<(), Failure> {
    match outcome {
        BatchTransactionOutcome::Committed => Ok(()),
        BatchTransactionOutcome::RejectedBeforeStart { detail }
        | BatchTransactionOutcome::StartTransportError {
            detail,
            rolled_back: true,
        }
        | BatchTransactionOutcome::RolledBack { detail } => {
            owned.pending = false;
            owned.pending_tx = None;
            let _ = save_ownership(path, owned);
            Err(Failure::from(detail))
        }
        BatchTransactionOutcome::StartTransportError {
            detail,
            rolled_back: false,
        }
        | BatchTransactionOutcome::IndeterminateRollback { detail }
        | BatchTransactionOutcome::IndeterminateCommit { detail } => {
            Err(Failure::uncertain(detail))
        }
    }
}

/// Core `run` pipeline runnable against any `SmartLinkRpc` implementation (live or mock).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_rpc<R: SmartLinkRpc>(
    device: &Device,
    revision: &str,
    apply: bool,
    operation_id: u64,
    session_generation: u64,
    src: Address,
    dst: Address,
    rpc: &mut R,
) -> Result<Value, Failure> {
    let path = state_path(device);
    let mut owned = load_ownership(&path).map_err(Failure::from)?;
    if owned.pending {
        return Err(Failure::uncertain(
            "previous SmartLink transaction is pending recovery; refusing to overwrite unknown state",
        ));
    }

    let mac_key = SecretMacKey::load_or_create().map_err(Failure::from)?;
    let mut seq = 1u32;
    let inventory = read_inventory(rpc, src, dst, &mut seq, &mac_key).map_err(Failure::from)?;
    let plan = compile_plan(device, &inventory, &owned);

    if !plan.blocked.is_empty() {
        let mut items: Vec<Value> = plan
            .blocked
            .iter()
            .map(|(id, kind, st, reason)| item_result(id, *kind, st, ItemOutcome::Blocked, reason))
            .collect();
        for slot in &plan.desired {
            if !slot.cleanup_disable {
                items.push(item_result(
                    slot.item_id.as_ref(),
                    ItemKind::Ssid,
                    "",
                    ItemOutcome::Blocked,
                    "blocked by unsupported item in device template",
                ));
            }
        }
        return Ok(json!({
            "items": items,
            "wifi_lifecycle": {},
            "wifi_objects": wifi_objects_view(&owned.slots, owned.pending),
            "readback_verified": false,
            "operation_error": "one or more items unsupported by HWTC SmartLink",
        }));
    }

    let changes: Vec<&DesiredSlot<'_>> = plan
        .desired
        .iter()
        .filter(|slot| {
            !slot_matches(
                slot,
                &inventory,
                owned.slots.get(&slot.wlan_index),
                &mac_key,
            )
        })
        .collect();

    if !apply {
        let mut items = Vec::new();
        let mut all_verified = true;
        let mut any_write_only_unverified = false;
        for slot in &plan.desired {
            if slot.cleanup_disable {
                continue;
            }
            let matched = slot_matches(
                slot,
                &inventory,
                owned.slots.get(&slot.wlan_index),
                &mac_key,
            );
            if !matched {
                all_verified = false;
                items.push(item_result(
                    slot.item_id.as_ref(),
                    ItemKind::Ssid,
                    "",
                    ItemOutcome::Drift,
                    "differs from SmartLink WLAN readback",
                ));
                continue;
            }
            let key_verified = inventory
                .slots
                .get(&slot.wlan_index)
                .is_some_and(|s| s.actual_key_mac.is_some());
            if key_verified {
                items.push(item_result(
                    slot.item_id.as_ref(),
                    ItemKind::Ssid,
                    "",
                    ItemOutcome::Verified,
                    "matches SmartLink WLAN readback",
                ));
            } else {
                all_verified = false;
                any_write_only_unverified = true;
                items.push(item_result(
                    slot.item_id.as_ref(),
                    ItemKind::Ssid,
                    "",
                    ItemOutcome::AcceptedUnverified,
                    "readable SmartLink WLAN parameters match; write-only passphrase cannot be verified by readback",
                ));
            }
        }
        let secret_readback = if any_write_only_unverified {
            "write_only_unverified"
        } else if all_verified {
            "verified"
        } else {
            "drift"
        };
        return Ok(json!({
            "items": items,
            "wifi_lifecycle": {},
            "wifi_objects": wifi_objects_view(&owned.slots, owned.pending),
            "readback_verified": all_verified,
            "secret_readback": secret_readback,
        }));
    }

    if changes.is_empty() {
        let active_indices: Vec<u32> = plan
            .desired
            .iter()
            .filter(|s| !s.cleanup_disable)
            .map(|s| s.wlan_index)
            .collect();
        let all_keys_read = all_active_keys_verified_from_readback(&active_indices, &inventory);
        let secret_readback = if all_keys_read {
            "verified"
        } else {
            "write_only_tracked"
        };
        let reason = if all_keys_read {
            "already converged on HWTC SmartLink"
        } else {
            "readable SmartLink parameters match; write-only key tracked by local ownership HMAC"
        };
        let items: Vec<Value> = plan
            .desired
            .iter()
            .filter(|slot| !slot.cleanup_disable)
            .map(|slot| {
                item_result(
                    slot.item_id.as_ref(),
                    ItemKind::Ssid,
                    "",
                    ItemOutcome::Verified,
                    reason,
                )
            })
            .collect();
        return Ok(json!({
            "items": items,
            "wifi_lifecycle": {},
            "wifi_objects": wifi_objects_view(&owned.slots, owned.pending),
            "readback_verified": true,
            "secret_readback": secret_readback,
        }));
    }

    let expected_slots: Vec<ExpectedSlotState> = changes
        .iter()
        .map(|slot| build_expected_state(slot, &mac_key))
        .collect();
    let key_only_change = changes
        .iter()
        .any(|slot| !slot.cleanup_disable && readable_desired_matches(slot, &inventory, &mac_key));
    let next_sync_code = inventory
        .device_info
        .sync_code
        .unwrap_or(0)
        .saturating_add(1);
    let pending_tx = PendingTransaction {
        operation_id,
        revision: revision.to_string(),
        session_generation,
        dispatched_at: now_secs(),
        sync_code: next_sync_code,
        expected_slots: expected_slots.clone(),
        item_meta: active_item_map(device),
        resume_attempts: 0,
        key_only_change,
    };

    owned.pending = true;
    owned.pending_tx = Some(pending_tx);
    owned.revision = revision.to_string();
    owned.operation_id = operation_id;
    owned.session_generation = session_generation;
    save_ownership(&path, &owned).map_err(Failure::from)?;

    let sync_base = now_secs() as i32;
    let wire_params: Vec<WlanBatchUpdate<'_>> = changes
        .iter()
        .enumerate()
        .map(|(idx, slot)| {
            let current_adv = inventory
                .slots
                .get(&slot.wlan_index)
                .and_then(|s| s.summary.ssid_advertised)
                .unwrap_or(true);
            WlanBatchUpdate {
                base: slot.to_wire_params(sync_base + idx as i32),
                ssid_advertised: (!slot.cleanup_disable && slot.ssid_advertised != current_adv)
                    .then_some(slot.ssid_advertised),
            }
        })
        .collect();

    let batch_outcome = execute_wlan_batch_transaction_with_advanced(
        rpc,
        src,
        dst,
        CALLER_ID,
        next_sync_code,
        SOURCE_CODE,
        &wire_params,
        &mut seq,
    );
    handle_batch_outcome(&path, &mut owned, batch_outcome)?;

    let post_inventory =
        read_inventory(rpc, src, dst, &mut seq, &mac_key).map_err(Failure::uncertain)?;
    let mismatches = format_readback_mismatches(&expected_slots, &post_inventory);
    if !mismatches.is_empty() {
        return Err(Failure::uncertain(format!(
            "SmartLink commit succeeded but post-commit readback did not match desired state ({mismatches})"
        )));
    }

    let active_indices: Vec<u32> = expected_slots
        .iter()
        .filter(|s| !s.cleanup_disable)
        .map(|s| s.wlan_index)
        .collect();
    let all_keys_read = all_active_keys_verified_from_readback(&active_indices, &post_inventory);

    record_owned_slots(&mut owned, &expected_slots);
    owned.pending = false;
    owned.pending_tx = None;
    save_ownership(&path, &owned).map_err(Failure::uncertain)?;

    let secret_readback = if all_keys_read {
        "verified"
    } else {
        "write_only_committed"
    };
    let item_reason = if all_keys_read {
        "verified via HWTC SmartLink readback"
    } else {
        "readable SmartLink parameters match; key commit succeeded (write-only key not returned)"
    };
    let items: Vec<Value> = plan
        .desired
        .iter()
        .filter(|slot| !slot.cleanup_disable)
        .map(|slot| {
            item_result(
                slot.item_id.as_ref(),
                ItemKind::Ssid,
                "",
                ItemOutcome::Verified,
                item_reason,
            )
        })
        .collect();

    Ok(json!({
        "items": items,
        "wifi_lifecycle": wifi_lifecycle_for_expected(&expected_slots),
        "wifi_objects": wifi_objects_view(&owned.slots, owned.pending),
        "readback_verified": true,
        "secret_readback": secret_readback,
        "write_performed": true,
    }))
}

/// Non-mutating observation path for interrupted SmartLink transactions.
pub(crate) fn observe_with_rpc<R: SmartLinkRpc>(
    device: &Device,
    src: Address,
    dst: Address,
    rpc: &mut R,
) -> Result<Value, Failure> {
    let path = state_path(device);
    let owned = load_ownership(&path).map_err(Failure::from)?;
    let Some(tx) = owned.pending_tx.as_ref() else {
        return Err(Failure::from("no pending SmartLink transaction to observe"));
    };
    let mac_key = SecretMacKey::load_or_create().map_err(Failure::from)?;
    let mut seq = 1u32;
    let inventory = read_inventory(rpc, src, dst, &mut seq, &mac_key).map_err(Failure::from)?;
    let allow_write_only = !tx.key_only_change;
    let matched = tx
        .expected_slots
        .iter()
        .all(|slot| expected_matches_inventory(slot, &inventory, allow_write_only));
    let comparison = if matched { "match" } else { "drift" };
    let items: Vec<Value> = tx
        .item_meta
        .iter()
        .map(|(id, (kind, service_type))| {
            json!({
                "id": id,
                "kind": kind,
                "service_type": service_type,
                "comparison": comparison,
            })
        })
        .collect();
    Ok(json!({
        "native_pending_operation_id": tx.operation_id,
        "native_pending_revision": tx.revision,
        "comparison": comparison,
        "readback_checked": true,
        "items": items,
    }))
}

/// Recovery path for interrupted SmartLink transactions (`Job::recover`).
pub(crate) fn recover_with_rpc<R: SmartLinkRpc>(
    device: &Device,
    apply: bool,
    rpc: &mut R,
    src: Address,
    dst: Address,
) -> Result<Value, Failure> {
    let path = state_path(device);
    let mut owned = load_ownership(&path).map_err(Failure::from)?;
    let Some(mut tx) = owned.pending_tx.clone() else {
        return Err(Failure::from("no pending SmartLink transaction to recover"));
    };
    let mac_key = SecretMacKey::load_or_create().map_err(Failure::from)?;
    let mut seq = 1u32;
    let inventory = read_inventory(rpc, src, dst, &mut seq, &mac_key).map_err(Failure::from)?;
    let active_indices: Vec<u32> = tx
        .expected_slots
        .iter()
        .filter(|s| !s.cleanup_disable)
        .map(|s| s.wlan_index)
        .collect();
    let allow_write_only_settlement = !tx.key_only_change;
    let matched = tx
        .expected_slots
        .iter()
        .all(|slot| expected_matches_inventory(slot, &inventory, allow_write_only_settlement));

    if matched {
        let all_keys_read = all_active_keys_verified_from_readback(&active_indices, &inventory);
        record_owned_slots(&mut owned, &tx.expected_slots);
        owned.pending = false;
        owned.pending_tx = None;
        save_ownership(&path, &owned).map_err(Failure::uncertain)?;

        let items: Vec<Value> = tx
            .item_meta
            .iter()
            .map(|(id, (kind, st))| {
                item_result(
                    id,
                    *kind,
                    st,
                    ItemOutcome::Verified,
                    "pending SmartLink transaction confirmed by readback",
                )
            })
            .collect();
        return Ok(json!({
            "settled": true,
            "settled_operation_id": tx.operation_id,
            "settled_revision": tx.revision,
            "recovery_outcome": "resumed_settled",
            "recovery_state": "none",
            "write_performed": false,
            "readback_verified": true,
            "secret_readback": if all_keys_read { "verified" } else { "write_only_committed" },
            "items": items,
            "wifi_lifecycle": wifi_lifecycle_for_expected(&tx.expected_slots),
            "wifi_objects": wifi_objects_view(&owned.slots, owned.pending),
        }));
    }

    if !apply {
        let mismatches = format_readback_mismatches(&tx.expected_slots, &inventory);
        let items = unresolved_items(
            &tx,
            "unknown",
            &format!(
                "pending SmartLink state drifted; manual or apply recovery required ({mismatches})"
            ),
        );
        return Ok(json!({
            "settled": false,
            "recovery_outcome": "still_uncertain",
            "recovery_state": "manual_required",
            "write_performed": false,
            "readback_verified": false,
            "items": items,
        }));
    }

    if tx.resume_attempts >= MAX_RECOVERY_ATTEMPTS {
        let items = unresolved_items(
            &tx,
            "unknown",
            "SmartLink pending transaction exceeded recovery retry cap; manual intervention required",
        );
        return Ok(json!({
            "settled": false,
            "recovery_outcome": "manual_required",
            "recovery_state": "manual_required",
            "write_performed": false,
            "readback_verified": false,
            "items": items,
        }));
    }

    let plan = compile_plan(device, &inventory, &owned);
    let Some(matching_desired) =
        current_plan_covers_expected(device, &plan, &inventory, &tx.expected_slots, &mac_key)
    else {
        let items = unresolved_items(
            &tx,
            "unknown",
            "current configuration does not cover pending SmartLink transaction; manual recovery required",
        );
        return Ok(json!({
            "settled": false,
            "recovery_outcome": "manual_required",
            "recovery_state": "manual_required",
            "write_performed": false,
            "readback_verified": false,
            "items": items,
        }));
    };

    tx.resume_attempts = tx.resume_attempts.saturating_add(1);
    owned.pending_tx = Some(tx.clone());
    save_ownership(&path, &owned).map_err(Failure::uncertain)?;

    // Clear any partial open SmartLink transaction before replaying remaining slots.
    if let Ok(rb) = rollback_transaction_request(src, dst, seq, CALLER_ID) {
        seq += 1;
        let _ = rpc.call(rb, "Rollback");
    }

    let sync_base = now_secs() as i32;
    let remaining_updates: Vec<WlanBatchUpdate<'_>> = matching_desired
        .iter()
        .enumerate()
        .filter(|(_, slot)| {
            tx.expected_slots
                .iter()
                .find(|exp| {
                    exp.wlan_index == slot.wlan_index && exp.cleanup_disable == slot.cleanup_disable
                })
                .is_some_and(|exp| {
                    !expected_matches_inventory(exp, &inventory, !tx.key_only_change)
                })
        })
        .map(|(idx, slot)| {
            let current_adv = inventory
                .slots
                .get(&slot.wlan_index)
                .and_then(|s| s.summary.ssid_advertised)
                .unwrap_or(true);
            WlanBatchUpdate {
                base: slot.to_wire_params(sync_base + idx as i32),
                ssid_advertised: (!slot.cleanup_disable && slot.ssid_advertised != current_adv)
                    .then_some(slot.ssid_advertised),
            }
        })
        .collect();

    let next_sync = inventory
        .device_info
        .sync_code
        .unwrap_or(tx.sync_code)
        .saturating_add(1);
    let batch_outcome = execute_wlan_batch_transaction_with_advanced(
        rpc,
        src,
        dst,
        CALLER_ID,
        next_sync,
        SOURCE_CODE,
        &remaining_updates,
        &mut seq,
    );

    if batch_outcome == BatchTransactionOutcome::Committed {
        let post_inventory =
            read_inventory(rpc, src, dst, &mut seq, &mac_key).map_err(Failure::uncertain)?;
        if tx
            .expected_slots
            .iter()
            .all(|slot| expected_matches_inventory(slot, &post_inventory, true))
        {
            let all_keys_read =
                all_active_keys_verified_from_readback(&active_indices, &post_inventory);
            record_owned_slots(&mut owned, &tx.expected_slots);
            owned.pending = false;
            owned.pending_tx = None;
            save_ownership(&path, &owned).map_err(Failure::uncertain)?;

            let items: Vec<Value> = tx
                .item_meta
                .iter()
                .map(|(id, (kind, st))| {
                    item_result(
                        id,
                        *kind,
                        st,
                        ItemOutcome::Verified,
                        "pending SmartLink transaction converged during recovery",
                    )
                })
                .collect();
            return Ok(json!({
                "settled": true,
                "settled_operation_id": tx.operation_id,
                "settled_revision": tx.revision,
                "recovery_outcome": "resumed_settled",
                "recovery_state": "none",
                "write_performed": true,
                "readback_verified": true,
                "secret_readback": if all_keys_read { "verified" } else { "write_only_committed" },
                "items": items,
                "wifi_lifecycle": wifi_lifecycle_for_expected(&tx.expected_slots),
                "wifi_objects": wifi_objects_view(&owned.slots, owned.pending),
            }));
        }
    }

    let exhausted = tx.resume_attempts >= MAX_RECOVERY_ATTEMPTS;
    let outcome_tag = if exhausted {
        "manual_required"
    } else {
        "still_uncertain"
    };
    let state_tag = if exhausted {
        "manual_required"
    } else {
        "retry_scheduled"
    };
    let items = unresolved_items(
        &tx,
        "unknown",
        "SmartLink recovery write did not converge; check device state",
    );
    Ok(json!({
        "settled": false,
        "recovery_outcome": outcome_tag,
        "recovery_state": state_tag,
        "write_performed": false,
        "readback_verified": false,
        "items": items,
    }))
}

async fn run_bound_rpc<F>(
    optical_sn: String,
    uncertain_on_join_err: bool,
    executor_name: &str,
    work: F,
) -> Result<Value, Failure>
where
    F: FnOnce(&mut RegistryRpcClient, Address, Address) -> Result<Value, Failure> + Send + 'static,
{
    crate::runtime::spawn_blocking(move || {
        let mut client =
            RegistryRpcClient::bind_optical(global_registry().clone(), &optical_sn, now_secs())
                .map_err(|e| Failure::from(format!("SmartLink session unavailable: {e}")))?;
        let src = client.src;
        let dst = client.dst;
        work(&mut client, src, dst)
    })
    .await
    .map_err(|_| {
        let msg = format!("SmartLink {executor_name} executor terminated");
        if uncertain_on_join_err {
            Failure::uncertain(msg)
        } else {
            Failure::from(msg)
        }
    })?
}

pub(crate) async fn observe(device: &Device, _epoch: u64) -> Result<Value, Failure> {
    let device = device.clone();
    run_bound_rpc(
        device.optical_sn.clone(),
        false,
        "observe",
        move |client, src, dst| observe_with_rpc(&device, src, dst, client),
    )
    .await
}

pub(crate) async fn recover_pending(
    device: Device,
    apply: bool,
    _operation_id: u64,
    _epoch: u64,
) -> Result<Value, Failure> {
    run_bound_rpc(
        device.optical_sn.clone(),
        true,
        "recovery",
        move |client, src, dst| recover_with_rpc(&device, apply, client, src, dst),
    )
    .await
}

pub(crate) async fn run(
    device: Device,
    apply: bool,
    _full: bool,
    revision: String,
    operation_id: u64,
    _epoch: u64,
) -> Result<Value, Failure> {
    run_bound_rpc(
        device.optical_sn.clone(),
        true,
        "provisioning",
        move |client, src, dst| {
            let gen = client.generation();
            run_with_rpc(
                &device,
                &revision,
                apply,
                operation_id,
                gen,
                src,
                dst,
                client,
            )
        },
    )
    .await
}
