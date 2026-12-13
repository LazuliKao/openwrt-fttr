//! Scheduler integration for V0 OpenWrt OMCI staged reconciliation and settlement.
use super::{command::Failure, model::*, storage};
use crate::{
    omci_management::{
        self as management,
        reconcile::{self, CompiledPlan, StageOutcome},
        Capabilities, Effect, Id, State, Status,
    },
    platform::openwrt::bearers::{BearerAction, BearerReply, BearerRequest, ServiceSpec},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    thread,
    time::{Duration, Instant},
};

fn ipc(command: &str, body: Option<&Value>, limit: u64) -> io::Result<Value> {
    let mut stream = UnixStream::connect(crate::ipc::SOCKET_PATH)?;
    stream.set_read_timeout(Some(Duration::from_secs(38)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(command.as_bytes())?;
    if let Some(body) = body {
        stream.write_all(b" ")?;
        serde_json::to_writer(&mut stream, body)?;
    }
    stream.write_all(b"\n")?;
    let mut bytes = Vec::new();
    stream.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("oversized local OMCI IPC response"));
    }
    serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid local OMCI IPC response"))
}

struct Target<'a> {
    serial: &'a str,
    onu_id: u8,
    generation: u64,
    auth_epoch: u64,
    deadline: Instant,
}

impl<'a> Target<'a> {
    fn resolve(serial: &'a str, auth_epoch: u64) -> io::Result<Self> {
        let status = ipc("STATUS", None, 8 * 1024 * 1024)?;
        let mut matches = status["sub_gateways"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|onu| onu["serial_number"] == serial && onu["state"] == "o5_operation");
        let found = matches
            .next()
            .filter(|_| matches.next().is_none())
            .ok_or_else(|| {
                io::Error::other("OpenWrt ONU registration is not uniquely established")
            })?;
        let onu_id = found["onu_id"]
            .as_u64()
            .and_then(|id| u8::try_from(id).ok())
            .ok_or_else(|| io::Error::other("missing ONU identifier"))?;
        let generation = found["business_status"]["generation"]
            .as_u64()
            .ok_or_else(|| io::Error::other("missing ONU registration generation"))?;
        Ok(Self {
            serial,
            onu_id,
            generation,
            auth_epoch,
            deadline: Instant::now() + Duration::from_secs(12 * 60),
        })
    }

    fn exchange(&self, data: &[u8]) -> io::Result<Vec<u8>> {
        if Instant::now() >= self.deadline
            || crate::omci_auth::serial_epoch(self.serial) != Some(self.auth_epoch)
        {
            return Err(io::Error::other("OpenWrt OMCI authorization expired"));
        }
        let result = ipc(
            "OMCI_MAILBOX",
            Some(&json!({
                "serial": self.serial,
                "onu_id": self.onu_id,
                "generation": self.generation,
                "management": data,
            })),
            8192,
        )
        .map_err(|_| io::Error::other("OpenWrt OMCI IPC unavailable"))?;
        if result["status"] != "success" {
            return Err(io::Error::other("OpenWrt OMCI request failed"));
        }
        if let Some(code) = result["management_result"].as_u64() {
            let kind = if data.first() == Some(&management::TX_STATUS) && code == 6 {
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::Other
            };
            return Err(io::Error::new(
                kind,
                format!("OpenWrt OMCI management result {code}"),
            ));
        }
        serde_json::from_value(result["management"].clone())
            .map_err(|_| io::Error::other("invalid OpenWrt OMCI reply"))
    }

    fn bearer(&self, action: BearerAction, desired: &OpenwrtTarget) -> io::Result<BearerReply> {
        if Instant::now() >= self.deadline
            || crate::omci_auth::serial_epoch(self.serial) != Some(self.auth_epoch)
        {
            return Err(io::Error::other("OpenWrt OMCI authorization expired"));
        }
        let request = BearerRequest {
            action,
            serial: self.serial.to_owned(),
            onu_id: self.onu_id,
            generation: self.generation,
            services: service_specs(desired),
        };
        let payload = serde_json::to_value(&request).map_err(io::Error::other)?;
        let raw = ipc("BEARER", Some(&payload), 65536)
            .map_err(|_| io::Error::other("host bearer IPC unavailable"))?;
        if raw["status"] != "success" {
            let reason = raw["error"]
                .as_str()
                .unwrap_or("host bearer operation failed");
            return Err(io::Error::other(reason));
        }
        serde_json::from_value(raw).map_err(|_| io::Error::other("invalid host bearer reply"))
    }
}

fn service_specs(desired: &OpenwrtTarget) -> Vec<ServiceSpec> {
    desired
        .networks
        .iter()
        .map(|net| ServiceSpec {
            id: net.id.to_string(),
            vid: net.vid.get(),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Settlement {
    Stopped,
    ResultUnknown,
    ProtocolConfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "stage")]
enum Gate {
    Pending,
    RecollectRequired { settlement: Settlement },
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    transaction: Id,
    serial: String,
    generation: u64,
    boot_id: Id,
    revision: String,
    operation: u64,
    gate: Gate,
}

fn path(device: &Device) -> String {
    storage::registry_path("/etc/fttr/openwrt-omci", &device.optical_sn)
}

fn read_pending(path: &str, serial: &str) -> Result<Option<Pending>, Failure> {
    let data = match storage::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(Failure::uncertain(
                "cannot read OpenWrt OMCI recovery record",
            ));
        }
    };
    let pending: Pending = serde_json::from_slice(&data)
        .map_err(|_| Failure::uncertain("invalid OpenWrt OMCI V0 recovery record"))?;
    if pending.serial != serial || pending.transaction == [0; 16] || pending.boot_id == [0; 16] {
        return Err(Failure::uncertain(
            "OpenWrt OMCI recovery record identity mismatch",
        ));
    }
    Ok(Some(pending))
}

fn write_pending(path: &str, pending: &Pending) -> Result<(), Failure> {
    let record = serde_json::to_vec(pending)
        .map_err(|_| Failure::uncertain("cannot encode V0 recovery record"))?;
    storage::write_atomic(path, &record, true)
        .map_err(|_| Failure::uncertain("cannot persist V0 recovery record"))
}

fn clear_pending(path: &str) -> Result<(), Failure> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(Failure::uncertain(
            "cannot clear completed OpenWrt OMCI recovery record",
        )),
    }
}

fn terminal(status: Status) -> Option<Settlement> {
    match (status.state, status.effect) {
        (State::Stopped, Effect::Unknown) => Some(Settlement::ResultUnknown),
        (State::Stopped, _) => Some(Settlement::Stopped),
        (State::Confirmed, _) => Some(Settlement::ProtocolConfirmed),
        _ => None,
    }
}

fn stop_old(
    exchange: &mut (impl FnMut(&[u8]) -> io::Result<Vec<u8>> + ?Sized),
    pending: &Pending,
    boot_id: Id,
) -> Result<Settlement, Failure> {
    if let Gate::RecollectRequired { settlement } = pending.gate {
        return Ok(settlement);
    }
    if boot_id != pending.boot_id {
        return Ok(Settlement::ResultUnknown);
    }
    let status = match management::transaction_status(
        exchange,
        management::TX_STATUS,
        pending.transaction,
    ) {
        Ok(status) => status,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Settlement::ResultUnknown),
        Err(_) => {
            return Err(Failure::uncertain(
                "OpenWrt OMCI transaction outcome is unavailable",
            ));
        }
    };
    if let Some(settlement) = terminal(status) {
        return Ok(settlement);
    }
    match management::transaction_status(exchange, management::TX_ABORT, pending.transaction) {
        Ok(stopped) => {
            terminal(stopped).ok_or_else(|| Failure::uncertain("OpenWrt OMCI has not stopped"))
        }
        Err(_) => Err(Failure::uncertain("OpenWrt OMCI has not stopped")),
    }
}

fn mark_recollect(
    path: &str,
    pending: &mut Pending,
    settlement: Settlement,
) -> Result<(), Failure> {
    if matches!(pending.gate, Gate::Pending) {
        pending.gate = Gate::RecollectRequired { settlement };
        write_pending(path, pending)?;
    }
    Ok(())
}

pub(super) fn has_recoverable_tx(device: &Device) -> bool {
    let pending_path = path(device);
    matches!(read_pending(&pending_path, &device.optical_sn), Ok(Some(_)))
}

fn recover_with(
    pending_path: &str,
    device: &Device,
    exchange: &mut (impl FnMut(&[u8]) -> io::Result<Vec<u8>> + ?Sized),
) -> Result<Value, Failure> {
    let mut pending = read_pending(pending_path, &device.optical_sn)?
        .ok_or_else(|| Failure::uncertain("no OpenWrt OMCI V0 transaction record"))?;
    let caps = management::capabilities(exchange)
        .map_err(|_| Failure::uncertain("cannot verify the registered ONU agent boot ID"))?;
    let settlement = stop_old(exchange, &pending, caps.boot_id)?;
    mark_recollect(pending_path, &mut pending, settlement)?;
    let items = device.openwrt.target.as_ref().map_or_else(Vec::new, |t| {
        build_item_outcomes(t, "drift", Some("recollect_required"))
    });
    Ok(json!({
        "result": "recollect_required",
        "settlement": settlement,
        "settled": true,
        "settled_matches_current": false,
        "settled_operation_id": pending.operation,
        "settled_revision": pending.revision,
        "operation_id": pending.operation,
        "recovery_outcome": "settled",
        "recovery_state": "none",
        "write_performed": false,
        "readback_verified": false,
        "items": items,
    }))
}

pub(super) fn recover(
    device: Device,
    _revision: String,
    auth_epoch: u64,
) -> Result<Value, Failure> {
    let pending_path = path(&device);
    let target = Target::resolve(&device.optical_sn, auth_epoch)
        .map_err(|_| Failure::uncertain("OpenWrt ONU registration unavailable for recovery"))?;
    let mut exchange = |data: &[u8]| target.exchange(data);
    recover_with(&pending_path, &device, &mut exchange)
}

fn opaque_revision() -> io::Result<[u8; 32]> {
    let a = management::random_id()?;
    let b = management::random_id()?;
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(&a);
    out[16..].copy_from_slice(&b);
    Ok(out)
}

fn check_effect(status: Status, pending_path: &str, pending: &mut Pending) -> Result<(), Failure> {
    if status.effect == Effect::Unknown {
        if status.state == State::Stopped {
            mark_recollect(pending_path, pending, Settlement::ResultUnknown)?;
        }
        return Err(Failure::uncertain(
            "OpenWrt OMCI commit outcome uncertain; recollection required",
        ));
    }
    if matches!(status.state, State::Stopping | State::Stopped) {
        if status.state == State::Stopped {
            mark_recollect(pending_path, pending, Settlement::Stopped)?;
        }
        return Err(Failure::uncertain(format!(
            "OpenWrt OMCI transaction stopped ({:?})",
            status.reason
        )));
    }
    Ok(())
}

fn wait_for_state(
    exchange: &mut (impl FnMut(&[u8]) -> io::Result<Vec<u8>> + ?Sized),
    tx_id: Id,
    expected: State,
    pending_path: &str,
    pending: &mut Pending,
    deadline: Instant,
    sleep: &mut (impl FnMut(Duration) + ?Sized),
) -> Result<Status, Failure> {
    loop {
        let status = management::transaction_status(exchange, management::TX_STATUS, tx_id)
            .map_err(|e| Failure::uncertain(format!("OpenWrt OMCI status unavailable: {e}")))?;
        check_effect(status, pending_path, pending)?;
        if status.state == expected {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = management::transaction_status(exchange, management::TX_ABORT, tx_id);
            return Err(Failure::uncertain(
                "OpenWrt OMCI stage timed out waiting for completion",
            ));
        }
        sleep(Duration::from_millis(250));
    }
}

fn wait_for_evidence(
    exchange: &mut (impl FnMut(&[u8]) -> io::Result<Vec<u8>> + ?Sized),
    caps: &Capabilities,
    tx_id: Id,
    stage: u8,
    compiled: &CompiledPlan,
    pending_path: &str,
    pending: &mut Pending,
    deadline: Instant,
    sleep: &mut (impl FnMut(Duration) + ?Sized),
) -> Result<Id, Failure> {
    loop {
        let (ev_id, ev_inv) =
            management::collect_stage(exchange, caps, tx_id, stage).map_err(|e| {
                Failure::uncertain(format!("OpenWrt OMCI stage {stage} read failed: {e}"))
            })?;
        match reconcile::verify_stage_evidence(stage, compiled, &ev_inv) {
            Ok(StageOutcome::Ready) => return Ok(ev_id),
            Ok(StageOutcome::Pending) => {
                if Instant::now() >= deadline {
                    return Err(Failure::uncertain(format!(
                        "OpenWrt OMCI stage {stage} remained pending past deadline"
                    )));
                }
                sleep(Duration::from_millis(400));
            }
            Err(err) => {
                let status = management::transaction_status(exchange, management::TX_ABORT, tx_id);
                if let Ok(st) = status {
                    if let Some(settlement) = terminal(st) {
                        let _ = mark_recollect(pending_path, pending, settlement);
                    }
                }
                return Err(Failure::uncertain(err.to_string()));
            }
        }
    }
}

fn build_item_outcomes(desired: &OpenwrtTarget, state: &str, reason: Option<&str>) -> Vec<Value> {
    super::templates::openwrt_items(desired)
        .into_iter()
        .map(|item| {
            json!({
                "id": item.id,
                "kind": item.kind,
                "service_type": item.service_type,
                "state": state,
                "reason": reason,
            })
        })
        .collect()
}

struct Env<'a> {
    generation: u64,
    exchange: &'a mut dyn FnMut(&[u8]) -> io::Result<Vec<u8>>,
    bearer: &'a mut dyn FnMut(BearerAction, &OpenwrtTarget) -> io::Result<BearerReply>,
    sleep: &'a mut dyn FnMut(Duration),
    new_tx: &'a mut dyn FnMut() -> io::Result<Id>,
    new_rev: &'a mut dyn FnMut() -> io::Result<[u8; 32]>,
}

fn execute_run(
    device: &Device,
    revision: &str,
    apply: bool,
    operation: u64,
    pending_path: &str,
    env: &mut Env<'_>,
) -> Result<Value, Failure> {
    if apply && !device.openwrt.managed {
        return Err("OpenWrt OMCI V0 management is disabled".into());
    }
    let desired = device
        .openwrt
        .target
        .as_ref()
        .ok_or("no complete OpenWrt OMCI V0 template")?;
    let caps =
        management::capabilities(&mut *env.exchange).map_err(|e| Failure::from(e.to_string()))?;

    let mut prior_pending = if apply {
        let mut loaded = read_pending(pending_path, &device.optical_sn)?;
        if let Some(ref mut pending) = loaded {
            let settlement = stop_old(&mut *env.exchange, pending, caps.boot_id)?;
            mark_recollect(pending_path, pending, settlement)?;
        }
        loaded
    } else {
        None
    };

    let (base_snap_id, inventory) = management::collect_baseline(&mut *env.exchange, &caps)
        .map_err(|e| Failure::from(e.to_string()))?;
    let compiled = match reconcile::compile_plan(&caps, &inventory, desired) {
        Ok(compiled) => compiled,
        Err(err) => {
            let checklist = reconcile::inventory_checklist(&inventory);
            let reason = err.to_string();
            return Ok(json!({
                "result": "blocked",
                "operation_error": reason,
                "checklist": checklist,
                "items": build_item_outcomes(desired, "blocked", Some(&reason)),
                "readback_verified": false,
                "write_attempted": false,
            }));
        }
    };

    if !apply {
        let bearer_status = (env.bearer)(BearerAction::Readback, desired).ok();
        return Ok(json!({
            "result": "planned",
            "preflight": compiled.preflight,
            "bearers": bearer_status,
            "items": build_item_outcomes(desired, "pending", None),
            "readback_verified": false,
            "write_attempted": false,
        }));
    }

    let prepared_bearers = (env.bearer)(BearerAction::Prepare, desired)
        .map_err(|e| Failure::from(format!("host L2 bearer preparation failed: {e}")))?;
    if !prepared_bearers.verified {
        let _ = (env.bearer)(BearerAction::Release, desired);
        return Err(Failure::from(
            "host L2 bearer verification failed prior to child transaction",
        ));
    }

    let tx_id = match (env.new_tx)() {
        Ok(id) => id,
        Err(e) => {
            let _ = (env.bearer)(BearerAction::Release, desired);
            return Err(Failure::from(e.to_string()));
        }
    };
    let rev_bytes = match (env.new_rev)() {
        Ok(rev) => rev,
        Err(e) => {
            let _ = (env.bearer)(BearerAction::Release, desired);
            return Err(Failure::from(e.to_string()));
        }
    };
    let mut pending = Pending {
        transaction: tx_id,
        serial: device.optical_sn.clone(),
        generation: env.generation,
        boot_id: caps.boot_id,
        revision: revision.to_owned(),
        operation,
        gate: Gate::Pending,
    };
    if let Err(err) = write_pending(pending_path, &pending) {
        let _ = (env.bearer)(BearerAction::Release, desired);
        return Err(err);
    }
    let _ = prior_pending.take();

    let stage_budget = Duration::from_secs(u64::from(caps.apply_s).clamp(120, 600));
    let begin_status = management::tx_begin(
        &mut *env.exchange,
        tx_id,
        base_snap_id,
        rev_bytes,
        compiled.bytes.0.len() as u32,
        compiled.digest,
    )
    .map_err(|e| Failure::uncertain(format!("V0 TX_BEGIN failed: {e}")))?;
    check_effect(begin_status, pending_path, &mut pending)?;

    let put_status = management::tx_put_all(&mut *env.exchange, tx_id, &compiled.bytes.0)
        .map_err(|e| Failure::uncertain(format!("V0 TX_PUT failed: {e}")))?;
    check_effect(put_status, pending_path, &mut pending)?;

    let prep_status = management::tx_prepare(&mut *env.exchange, tx_id)
        .map_err(|e| Failure::uncertain(format!("V0 TX_PREPARE failed: {e}")))?;
    check_effect(prep_status, pending_path, &mut pending)?;

    let prepare_deadline = Instant::now() + Duration::from_secs(60);
    wait_for_state(
        &mut *env.exchange,
        tx_id,
        State::Prepared,
        pending_path,
        &mut pending,
        prepare_deadline,
        env.sleep,
    )?;

    let tx_deadline = Instant::now() + stage_budget;
    let adv1 = management::tx_advance(&mut *env.exchange, tx_id, 1, [0; 16])
        .map_err(|e| Failure::uncertain(format!("V0 TX_ADVANCE(1) failed: {e}")))?;
    check_effect(adv1, pending_path, &mut pending)?;

    wait_for_state(
        &mut *env.exchange,
        tx_id,
        State::NetworkObserve,
        pending_path,
        &mut pending,
        tx_deadline,
        env.sleep,
    )?;

    let ev1_id = wait_for_evidence(
        &mut *env.exchange,
        &caps,
        tx_id,
        1,
        &compiled,
        pending_path,
        &mut pending,
        tx_deadline,
        env.sleep,
    )?;

    let host_stage1 = (env.bearer)(BearerAction::Readback, desired)
        .map_err(|e| Failure::uncertain(format!("host bearer stage 1 readback failed: {e}")))?;
    if !host_stage1.verified {
        let _ = management::transaction_status(&mut *env.exchange, management::TX_ABORT, tx_id);
        return Err(Failure::uncertain(
            "host bearer verification failed after stage 1",
        ));
    }

    let adv2 = management::tx_advance(&mut *env.exchange, tx_id, 2, ev1_id)
        .map_err(|e| Failure::uncertain(format!("V0 TX_ADVANCE(2) failed: {e}")))?;
    check_effect(adv2, pending_path, &mut pending)?;

    wait_for_state(
        &mut *env.exchange,
        tx_id,
        State::FinalObserve,
        pending_path,
        &mut pending,
        tx_deadline,
        env.sleep,
    )?;

    let ev2_id = wait_for_evidence(
        &mut *env.exchange,
        &caps,
        tx_id,
        2,
        &compiled,
        pending_path,
        &mut pending,
        tx_deadline,
        env.sleep,
    )?;

    let confirm_status = management::tx_confirm(&mut *env.exchange, tx_id, ev2_id)
        .map_err(|e| Failure::uncertain(format!("V0 TX_CONFIRM failed: {e}")))?;
    if confirm_status.state != State::Confirmed || confirm_status.effect == Effect::Unknown {
        check_effect(confirm_status, pending_path, &mut pending)?;
        return Err(Failure::uncertain(
            "V0 TX_CONFIRM did not reach confirmed state",
        ));
    }

    // Independent post-confirm readback on the child + host bearers.
    let (_, readback_inv) =
        management::collect_baseline(&mut *env.exchange, &caps).map_err(|e| {
            let _ = mark_recollect(pending_path, &mut pending, Settlement::ProtocolConfirmed);
            Failure::uncertain(format!("V0 post-confirm readback failed: {e}"))
        })?;
    if let Err(err) = reconcile::verify_full_readback(&readback_inv, desired) {
        let _ = mark_recollect(pending_path, &mut pending, Settlement::ProtocolConfirmed);
        return Err(Failure::uncertain(err.to_string()));
    }
    let host_readback = (env.bearer)(BearerAction::Readback, desired).map_err(|e| {
        let _ = mark_recollect(pending_path, &mut pending, Settlement::ProtocolConfirmed);
        Failure::uncertain(format!("host bearer post-confirm readback failed: {e}"))
    })?;
    if !host_readback.verified {
        let _ = mark_recollect(pending_path, &mut pending, Settlement::ProtocolConfirmed);
        return Err(Failure::uncertain(
            "host bearer verification failed after child confirmation",
        ));
    }

    clear_pending(pending_path)?;

    let released = (env.bearer)(BearerAction::Release, desired).ok();
    let pending_cleanup = released.as_ref().is_none_or(|r| r.pending_cleanup);

    Ok(json!({
        "result": "applied",
        "revision": revision,
        "preflight": compiled.preflight,
        "bearers": host_readback,
        "pending_cleanup": pending_cleanup,
        "items": build_item_outcomes(desired, "verified", None),
        "readback_verified": true,
        "write_attempted": true,
        "write_performed": true,
        "effect_uncertain": false,
    }))
}

pub(super) fn run(
    device: Device,
    revision: String,
    apply: bool,
    operation: u64,
    auth_epoch: u64,
) -> Result<Value, Failure> {
    if apply && !device.openwrt.managed {
        return Err("OpenWrt OMCI V0 management is disabled".into());
    }
    if device.openwrt.target.is_none() {
        return Err("no complete OpenWrt OMCI V0 template".into());
    }
    let target = Target::resolve(&device.optical_sn, auth_epoch)
        .map_err(|e| Failure::from(e.to_string()))?;
    let pending_path = path(&device);
    let mut exchange = |data: &[u8]| target.exchange(data);
    let mut bearer = |action: BearerAction, desired: &OpenwrtTarget| target.bearer(action, desired);
    let mut sleep = |d: Duration| thread::sleep(d);
    let mut new_tx = management::random_id;
    let mut new_rev = opaque_revision;
    let mut env = Env {
        generation: target.generation,
        exchange: &mut exchange,
        bearer: &mut bearer,
        sleep: &mut sleep,
        new_tx: &mut new_tx,
        new_rev: &mut new_rev,
    };
    execute_run(
        &device,
        &revision,
        apply,
        operation,
        &pending_path,
        &mut env,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::WifiSecurity;
    use crate::omci_management::{
        locator_id, Capability, FieldCapability, FieldValue, Inventory, Object, PackageState,
    };
    use crate::platform::openwrt::bearers::{BearerOwnership, BearerRecord, BearerScope};
    use sha2::{Digest, Sha256};
    use std::num::NonZeroU16;

    fn pending() -> Pending {
        Pending {
            transaction: [1; 16],
            serial: "TEST12345678".into(),
            generation: 7,
            boot_id: [2; 16],
            revision: "fixture-revision".into(),
            operation: 3,
            gate: Gate::Pending,
        }
    }

    #[test]
    fn unknown_effect_waits_for_old_writer_to_stop_before_recollection() {
        let path = std::env::temp_dir()
            .join(format!("fttr-v0-stopping-{}.json", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let mut record = pending();
        write_pending(&path, &record).unwrap();
        let stopping = Status::decode(&[9, 6, 2, 0, 0, 0, 0, 0, 0]).unwrap();
        assert!(check_effect(stopping, &path, &mut record).is_err());
        assert!(matches!(record.gate, Gate::Pending));
        assert!(matches!(
            read_pending(&path, &record.serial).unwrap().unwrap().gate,
            Gate::Pending
        ));
        let mut calls = Vec::new();
        let mut exchange = |request: &[u8]| -> io::Result<Vec<u8>> {
            calls.push(request[0]);
            Ok(vec![9, 6, 2, 0, 0, 0, 0, 0, 0])
        };
        assert!(stop_old(&mut exchange, &record, record.boot_id).is_err());
        assert_eq!(calls, [management::TX_STATUS, management::TX_ABORT]);
        let stopped = Status::decode(&[10, 6, 2, 0, 0, 0, 0, 0, 0]).unwrap();
        assert!(check_effect(stopped, &path, &mut record).is_err());
        assert!(matches!(
            record.gate,
            Gate::RecollectRequired {
                settlement: Settlement::ResultUnknown
            }
        ));
        std::fs::remove_file(path).unwrap();
    }

    fn cbor_head(out: &mut Vec<u8>, major: u8, n: usize) {
        match n {
            0..=23 => out.push(major | n as u8),
            24..=255 => {
                out.push(major | 24);
                out.push(n as u8);
            }
            _ => {
                out.push(major | 25);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
        }
    }
    fn cbor_text(out: &mut Vec<u8>, s: &str) {
        cbor_head(out, 0x60, s.len());
        out.extend_from_slice(s.as_bytes());
    }
    fn cbor_id(out: &mut Vec<u8>, id: &Id) {
        out.push(0x50);
        out.extend_from_slice(id);
    }
    fn encode_snapshot_doc(
        boot_id: Id,
        subject: Id,
        stage: u8,
        caps: &[Capability],
        objects: &[Object],
        observations: &[(Id, u8, u8)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        cbor_head(&mut out, 0x80, 9);
        cbor_head(&mut out, 0, 0);
        cbor_head(&mut out, 0, usize::from(stage != 0));
        cbor_id(&mut out, &boot_id);
        cbor_id(&mut out, &subject);
        cbor_head(&mut out, 0, usize::from(stage));
        cbor_head(&mut out, 0x80, 4);
        for pkg in 1..=4 {
            cbor_head(&mut out, 0x80, 2);
            cbor_head(&mut out, 0, pkg);
            cbor_head(&mut out, 0, if pkg <= 3 { 1 } else { 0 });
        }
        cbor_head(&mut out, 0x80, caps.len());
        for cap in caps {
            cbor_head(&mut out, 0x80, 5);
            cbor_head(&mut out, 0, cap.package.into());
            cbor_text(&mut out, &cap.kind);
            cbor_head(&mut out, 0, cap.actions.into());
            cbor_head(&mut out, 0, cap.check_mask.into());
            cbor_head(&mut out, 0x80, cap.fields.len());
            for f in &cap.fields {
                cbor_head(&mut out, 0x80, 3);
                cbor_text(&mut out, &f.name);
                cbor_head(&mut out, 0, f.kind_mask.into());
                if let Some(allowed) = &f.allowed_text {
                    cbor_head(&mut out, 0x80, allowed.len());
                    for s in allowed {
                        cbor_text(&mut out, s);
                    }
                } else {
                    out.push(0xf6);
                }
            }
        }
        let mut sorted_objs: Vec<&Object> = objects.iter().collect();
        sorted_objs.sort_by_key(|o| o.id);
        cbor_head(&mut out, 0x80, sorted_objs.len());
        for obj in sorted_objs {
            cbor_head(&mut out, 0x80, 7);
            cbor_id(&mut out, &obj.id);
            cbor_head(&mut out, 0, obj.package.into());
            cbor_text(&mut out, &obj.kind);
            cbor_head(&mut out, 0, obj.source.into());
            if let Some(sel) = &obj.selector {
                cbor_text(&mut out, sel);
            } else {
                out.push(0xf6);
            }
            cbor_head(&mut out, 0, obj.flags.into());
            let mut fields: Vec<&(String, FieldValue)> = obj.fields.iter().collect();
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            cbor_head(&mut out, 0x80, fields.len());
            for (k, v) in fields {
                cbor_head(&mut out, 0x80, 3);
                cbor_text(&mut out, k);
                match v {
                    FieldValue::Text(t) => {
                        cbor_head(&mut out, 0, 0);
                        cbor_text(&mut out, t);
                    }
                    FieldValue::List(list) => {
                        cbor_head(&mut out, 0, 1);
                        cbor_head(&mut out, 0x80, list.len());
                        for item in list {
                            cbor_text(&mut out, item);
                        }
                    }
                    FieldValue::SecretPresent(b) => {
                        cbor_head(&mut out, 0, 2);
                        out.push(if *b { 0xf5 } else { 0xf4 });
                    }
                    FieldValue::Reference(id) => {
                        cbor_head(&mut out, 0, 3);
                        cbor_id(&mut out, id);
                    }
                    FieldValue::References(ids) => {
                        cbor_head(&mut out, 0, 4);
                        cbor_head(&mut out, 0x80, ids.len());
                        for id in ids {
                            cbor_id(&mut out, id);
                        }
                    }
                    FieldValue::Number(n) => {
                        cbor_head(&mut out, 0, 9);
                        cbor_head(&mut out, 0, (*n).into());
                    }
                    FieldValue::Boolean(b) => {
                        cbor_head(&mut out, 0, 10);
                        out.push(if *b { 0xf5 } else { 0xf4 });
                    }
                    _ => unreachable!(),
                }
            }
        }
        let mut obs = observations.to_vec();
        obs.sort_by_key(|&(id, chk, _)| (id, chk));
        cbor_head(&mut out, 0x80, obs.len());
        for (id, chk, outcome) in obs {
            cbor_head(&mut out, 0x80, 3);
            cbor_id(&mut out, &id);
            cbor_head(&mut out, 0, chk.into());
            cbor_head(&mut out, 0, outcome.into());
        }
        out
    }

    #[test]
    fn v0_same_boot_transport_failure_does_not_settle_pending() {
        let pending = pending();
        let mut calls = 0;
        let mut exchange = |request: &[u8]| {
            calls += 1;
            assert_eq!(&request[..2], &[management::TX_STATUS, 0]);
            assert_eq!(&request[2..], &pending.transaction);
            Err(io::ErrorKind::TimedOut.into())
        };
        assert!(stop_old(&mut exchange, &pending, pending.boot_id).is_err());
        assert_eq!(calls, 1);
        assert_eq!(
            stop_old(
                &mut |_| panic!("changed boot ID requires a fresh baseline"),
                &pending,
                [3; 16]
            )
            .ok(),
            Some(Settlement::ResultUnknown)
        );
        assert_eq!(
            stop_old(
                &mut |_| Err(io::ErrorKind::NotFound.into()),
                &pending,
                pending.boot_id
            )
            .ok(),
            Some(Settlement::ResultUnknown)
        );
    }

    #[test]
    fn v0_uncertain_commit_only_stops_and_terminal_confirm_only_settles_old_transaction() {
        let pending = pending();
        let mut calls = Vec::new();
        let mut exchange = |request: &[u8]| {
            calls.push(request[0]);
            assert_eq!(&request[2..], &pending.transaction);
            match request[0] {
                management::TX_STATUS => Ok(vec![9, 6, 2, 0, 0, 0, 5, 0, 1]),
                management::TX_ABORT => Ok(vec![10, 6, 2, 0, 0, 0, 5, 0, 0]),
                _ => panic!("an unresolved transaction must not be advanced"),
            }
        };
        assert_eq!(
            stop_old(&mut exchange, &pending, pending.boot_id).ok(),
            Some(Settlement::ResultUnknown)
        );
        assert_eq!(calls, [management::TX_STATUS, management::TX_ABORT]);
        let confirmed = |request: &[u8]| {
            assert_eq!(request[0], management::TX_STATUS);
            Ok(vec![8, 0, 1, 0, 0, 0, 5, 0, 0])
        };
        assert_eq!(
            stop_old(&mut { confirmed }, &pending, pending.boot_id).ok(),
            Some(Settlement::ProtocolConfirmed)
        );
    }

    #[test]
    fn v0_full_staged_run_persists_pending_verifies_readback_and_clears_on_confirm() {
        let boot_id = [0x11; 16];
        let wlan_bid = BusinessId([0xaa; 16]);
        let net_bid = BusinessId([0xbb; 16]);
        let desired = OpenwrtTarget {
            wlans: vec![OpenwrtWlan {
                id: wlan_bid,
                band: RadioBand::Ghz2,
                ssid: "TestLab".into(),
                enabled: true,
                broadcast: true,
                security: WlanSecurity::Keyed {
                    mode: WifiSecurity::Wpa2Psk,
                    key: "supersecret".into(),
                },
            }],
            networks: vec![OpenwrtNetwork {
                id: net_bid,
                vid: NonZeroU16::new(4093).unwrap(),
                ports: vec![],
                wlans: vec![wlan_bid],
                classification: vec!["OTHER".into()],
            }],
        };
        let mut device = Device {
            id: "dev1".into(),
            optical_sn: "H3CT00001234".into(),
            cwmp_id: "pending:H3CT00001234".into(),
            omci_adapter: "generic".into(),
            bootstrap_adapter: "none".into(),
            provisioning_adapter: "openwrt-omci".into(),
            openwrt: OpenwrtTargets {
                managed: true,
                target: Some(desired.clone()),
            },
            resolved_contract: None,
            connection_request: ConnectionRequest::default(),
            items: Vec::new(),
            wifi_cleanup: String::new(),
            wifi_cleanup_reserved: false,
            wifi_preserve: std::collections::BTreeSet::new(),
        };
        let _ = &mut device;

        let cap = |package, kind: &str, actions, check_mask, fields: &[(&str, u16)]| Capability {
            package,
            kind: kind.into(),
            actions,
            check_mask,
            fields: fields
                .iter()
                .map(|&(name, kind_mask)| FieldCapability {
                    name: name.into(),
                    kind_mask,
                    allowed_text: None,
                })
                .collect(),
        };
        let caps_list = vec![
            cap(
                1,
                "device",
                7,
                0x1fe,
                &[
                    ("ifname", 1 << 3),
                    ("name", 1),
                    ("ports", 1 << 4),
                    ("type", 1),
                    ("vid", 1 << 9),
                ],
            ),
            cap(
                1,
                "interface",
                7,
                0x1fe,
                &[("device", 1 << 3), ("proto", 1)],
            ),
            cap(
                2,
                "wifi-iface",
                7,
                0x1fe,
                &[
                    ("device", 1 << 3),
                    ("disabled", 1 << 10),
                    ("encryption", 1),
                    ("hidden", 1 << 10),
                    ("key", (1 << 5) | (1 << 6)),
                    ("mode", 1),
                    ("network", (1 << 3) | (1 << 5)),
                    ("ssid", 1),
                ],
            ),
            cap(5, "port", 0, 0x1fe, &[]),
            cap(5, "wlan-set", 0, 0x1fe, &[]),
        ];

        let uplink_id = locator_id(5, "port", 2, "uplink");
        let radio0_id = locator_id(2, "wifi-device", 0, "radio0");
        let default_wlan_id = locator_id(2, "wifi-iface", 0, "default_radio0");
        let wlan_set_id = locator_id(5, "wlan-set", 2, "wlan");

        let before_objs = vec![
            Object {
                id: radio0_id,
                package: 2,
                kind: "wifi-device".into(),
                source: 0,
                selector: Some("radio0".into()),
                flags: 1,
                fields: vec![
                    ("available".into(), FieldValue::Boolean(true)),
                    ("band".into(), FieldValue::Text("2g".into())),
                    (
                        "encryption".into(),
                        FieldValue::List(vec!["none".into(), "psk2".into()]),
                    ),
                ],
            },
            Object {
                id: default_wlan_id,
                package: 2,
                kind: "wifi-iface".into(),
                source: 0,
                selector: Some("default_radio0".into()),
                flags: 0,
                fields: vec![],
            },
            Object {
                id: uplink_id,
                package: 5,
                kind: "port".into(),
                source: 2,
                selector: Some("uplink".into()),
                flags: 1,
                fields: vec![
                    ("available".into(), FieldValue::Boolean(true)),
                    ("tagged".into(), FieldValue::Boolean(true)),
                ],
            },
            Object {
                id: wlan_set_id,
                package: 5,
                kind: "wlan-set".into(),
                source: 2,
                selector: Some("wlan".into()),
                flags: 1,
                fields: vec![(
                    "members".into(),
                    FieldValue::References(vec![default_wlan_id]),
                )],
            },
        ];

        // Compute deterministic post-confirm objects matching OpenwrtTarget.
        let inv_before = Inventory {
            packages: [
                PackageState::Complete,
                PackageState::Complete,
                PackageState::Absent,
                PackageState::Absent,
            ],
            capabilities: caps_list.clone(),
            objects: before_objs.clone(),
            observations: vec![],
        };
        let mut caps_body = [0u8; 35];
        caps_body[0..2].copy_from_slice(&3u16.to_be_bytes());
        caps_body[2..18].copy_from_slice(&boot_id);
        caps_body[18..22].copy_from_slice(&65_536u32.to_be_bytes());
        caps_body[22..26].copy_from_slice(&65_536u32.to_be_bytes());
        caps_body[26..28].copy_from_slice(&300u16.to_be_bytes());
        caps_body[28] = 0x0f;
        caps_body[31..33].copy_from_slice(&512u16.to_be_bytes());
        caps_body[33..35].copy_from_slice(&8192u16.to_be_bytes());
        let caps_decoded = Capabilities::decode(&caps_body).unwrap();
        let compiled = reconcile::compile_plan(&caps_decoded, &inv_before, &desired).unwrap();

        let u_name = compiled
            .preflight
            .objects
            .iter()
            .find(|o| o.name.as_deref().is_some_and(|n| n.starts_with("fttr_u_")))
            .unwrap()
            .name
            .clone()
            .unwrap();
        let b_name = compiled
            .preflight
            .objects
            .iter()
            .find(|o| o.name.as_deref().is_some_and(|n| n.starts_with("fttr_b_")))
            .unwrap()
            .name
            .clone()
            .unwrap();
        let i_name = compiled
            .preflight
            .objects
            .iter()
            .find(|o| o.name.as_deref().is_some_and(|n| n.starts_with("fttr_i_")))
            .unwrap()
            .name
            .clone()
            .unwrap();
        let w_name = compiled
            .preflight
            .objects
            .iter()
            .find(|o| o.name.as_deref().is_some_and(|n| n.starts_with("fttr_w_")))
            .unwrap()
            .name
            .clone()
            .unwrap();
        let u_id = locator_id(1, "device", 0, &u_name);
        let b_id = locator_id(1, "device", 0, &b_name);
        let i_id = locator_id(1, "interface", 0, &i_name);
        let w_id = locator_id(2, "wifi-iface", 0, &w_name);

        let after_objs = vec![
            Object {
                id: u_id,
                package: 1,
                kind: "device".into(),
                source: 0,
                selector: Some(u_name.clone()),
                flags: 0,
                fields: vec![
                    ("ifname".into(), FieldValue::Reference(uplink_id)),
                    ("name".into(), FieldValue::Text(u_name)),
                    ("type".into(), FieldValue::Text("8021q".into())),
                    ("vid".into(), FieldValue::Number(4093)),
                ],
            },
            Object {
                id: b_id,
                package: 1,
                kind: "device".into(),
                source: 0,
                selector: Some(b_name.clone()),
                flags: 0,
                fields: vec![
                    ("name".into(), FieldValue::Text(b_name)),
                    ("ports".into(), FieldValue::References(vec![u_id])),
                    ("type".into(), FieldValue::Text("bridge".into())),
                ],
            },
            Object {
                id: i_id,
                package: 1,
                kind: "interface".into(),
                source: 0,
                selector: Some(i_name),
                flags: 0,
                fields: vec![
                    ("device".into(), FieldValue::Reference(b_id)),
                    ("proto".into(), FieldValue::Text("none".into())),
                ],
            },
            Object {
                id: radio0_id,
                package: 2,
                kind: "wifi-device".into(),
                source: 0,
                selector: Some("radio0".into()),
                flags: 1,
                fields: before_objs[0].fields.clone(),
            },
            Object {
                id: w_id,
                package: 2,
                kind: "wifi-iface".into(),
                source: 0,
                selector: Some(w_name),
                flags: 0,
                fields: vec![
                    ("device".into(), FieldValue::Reference(radio0_id)),
                    ("disabled".into(), FieldValue::Boolean(false)),
                    ("encryption".into(), FieldValue::Text("psk2".into())),
                    ("hidden".into(), FieldValue::Boolean(false)),
                    ("key".into(), FieldValue::SecretPresent(true)),
                    ("mode".into(), FieldValue::Text("ap".into())),
                    ("network".into(), FieldValue::References(vec![i_id])),
                    ("ssid".into(), FieldValue::Text("TestLab".into())),
                ],
            },
            before_objs[2].clone(),
            Object {
                id: wlan_set_id,
                package: 5,
                kind: "wlan-set".into(),
                source: 2,
                selector: Some("wlan".into()),
                flags: 1,
                fields: vec![("members".into(), FieldValue::References(vec![w_id]))],
            },
        ];

        let tx_id = [0x44; 16];
        let stage1_obs: Vec<(Id, u8, u8)> = compiled
            .required_checks
            .iter()
            .filter(|&&(s, _, _)| s == 1)
            .map(|&(_, id, c)| (id, c, 0))
            .collect();
        let stage2_obs: Vec<(Id, u8, u8)> = compiled
            .required_checks
            .iter()
            .filter(|&&(s, _, _)| s == 2)
            .map(|&(_, id, c)| (id, c, 0))
            .collect();

        let pending_file = std::env::temp_dir()
            .join(format!("fttr-omci-e2e-{}.json", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let _ = std::fs::remove_file(&pending_file);

        let mut phase = 0u8;
        let mut active_snap = Vec::new();
        let mut received = 0u32;
        let mut current_state = 0u8;
        let mut current_effect = 0u8;

        let mut exchange = |req: &[u8]| -> io::Result<Vec<u8>> {
            match req[0] {
                management::CAPS => Ok(caps_body.to_vec()),
                management::SNAP_OPEN => {
                    let scope = req[18];
                    let subject: Id = req[19..35].try_into().unwrap();
                    active_snap = if scope == 0 {
                        let objs = if phase == 0 {
                            &before_objs
                        } else {
                            &after_objs
                        };
                        encode_snapshot_doc(boot_id, [0; 16], 0, &caps_list, objs, &[])
                    } else if phase == 1 {
                        encode_snapshot_doc(boot_id, subject, 1, &[], &after_objs[..3], &stage1_obs)
                    } else {
                        encode_snapshot_doc(boot_id, subject, 2, &[], &after_objs, &stage2_obs)
                    };
                    let mut reply = (active_snap.len() as u32).to_be_bytes().to_vec();
                    reply.extend_from_slice(&Sha256::digest(&active_snap));
                    Ok(reply)
                }
                management::SNAP_READ => {
                    let offset = u32::from_be_bytes(req[18..22].try_into().unwrap()) as usize;
                    let end = (offset + 250).min(active_snap.len());
                    let mut reply = req[18..22].to_vec();
                    reply.extend_from_slice(&active_snap[offset..end]);
                    Ok(reply)
                }
                management::SNAP_CLOSE => Ok(Vec::new()),
                management::TX_BEGIN => {
                    // Pending record MUST already exist on disk before TX_BEGIN!
                    assert!(std::path::Path::new(&pending_file).exists());
                    received = 0;
                    current_state = 1;
                    current_effect = 0;
                    Ok(vec![1, 0, 0, 0, 0, 0, 0, 0, 0])
                }
                management::TX_PUT => {
                    let offset = u32::from_be_bytes(req[18..22].try_into().unwrap());
                    assert_eq!(offset, received);
                    received += (req.len() - 22) as u32;
                    let mut out = vec![1, 0, 0];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_PREPARE => {
                    current_state = 3;
                    let mut out = vec![3, 0, 0];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_ADVANCE => {
                    let stage = req[18];
                    phase = stage;
                    current_effect = 1;
                    current_state = if stage == 1 { 5 } else { 7 };
                    let mut out = vec![current_state, 0, current_effect];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&300u16.to_be_bytes());
                    Ok(out)
                }
                management::TX_STATUS => {
                    let mut out = vec![current_state, 0, current_effect];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_CONFIRM => {
                    current_state = 8;
                    let mut out = vec![8, 0, 1];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                _ => panic!("unexpected op {}", req[0]),
            }
        };

        let mut bearer_calls = Vec::new();
        let mut bearer = |action: BearerAction, _: &OpenwrtTarget| -> io::Result<BearerReply> {
            bearer_calls.push(action);
            Ok(BearerReply {
                status: "success".into(),
                verified: true,
                pending_cleanup: false,
                bearers: vec![BearerRecord {
                    service_id: net_bid.to_string(),
                    vid: 4093,
                    scope: BearerScope::DownstreamBridge,
                    bridge: "br-lan".into(),
                    vport: "fttr1".into(),
                    gem_id: 256,
                    ownership: BearerOwnership::Borrowed,
                    bridge_self_created: false,
                    verified: true,
                }],
                released: vec![],
            })
        };
        let mut sleep = |_: Duration| {};
        let mut new_tx = || Ok(tx_id);
        let mut new_rev = || Ok([0x77; 32]);
        let mut env = Env {
            generation: 7,
            exchange: &mut exchange,
            bearer: &mut bearer,
            sleep: &mut sleep,
            new_tx: &mut new_tx,
            new_rev: &mut new_rev,
        };

        let result = execute_run(&device, "rev1", true, 99, &pending_file, &mut env).unwrap();
        assert_eq!(result["result"], "applied");
        assert_eq!(result["readback_verified"], true);
        assert_eq!(result["pending_cleanup"], false);
        assert_eq!(
            bearer_calls,
            [
                BearerAction::Prepare,
                BearerAction::Readback,
                BearerAction::Readback,
                BearerAction::Release
            ]
        );
        assert!(!std::path::Path::new(&pending_file).exists());
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("supersecret"));
    }

    struct BaseFixture {
        boot_id: Id,
        caps_body: [u8; 35],
        caps_decoded: Capabilities,
        caps_list: Vec<Capability>,
        wlan_set_id: Id,
        before_objs: Vec<Object>,
    }

    fn base_fixture(boot_id: Id) -> BaseFixture {
        let cap = |package, kind: &str, actions, check_mask, fields: &[(&str, u16)]| Capability {
            package,
            kind: kind.into(),
            actions,
            check_mask,
            fields: fields
                .iter()
                .map(|&(name, kind_mask)| FieldCapability {
                    name: name.into(),
                    kind_mask,
                    allowed_text: None,
                })
                .collect(),
        };
        let caps_list = vec![
            cap(
                1,
                "device",
                7,
                0x1fe,
                &[
                    ("ifname", 1 << 3),
                    ("name", 1),
                    ("ports", 1 << 4),
                    ("type", 1),
                    ("vid", 1 << 9),
                ],
            ),
            cap(
                1,
                "interface",
                7,
                0x1fe,
                &[("device", 1 << 3), ("proto", 1)],
            ),
            cap(
                2,
                "wifi-iface",
                7,
                0x1fe,
                &[
                    ("device", 1 << 3),
                    ("disabled", 1 << 10),
                    ("encryption", 1),
                    ("hidden", 1 << 10),
                    ("key", (1 << 5) | (1 << 6)),
                    ("mode", 1),
                    ("network", (1 << 3) | (1 << 5)),
                    ("ssid", 1),
                ],
            ),
            cap(5, "port", 0, 0x1fe, &[]),
            cap(5, "wlan-set", 0, 0x1fe, &[]),
        ];
        let uplink_id = locator_id(5, "port", 2, "uplink");
        let radio0_id = locator_id(2, "wifi-device", 0, "radio0");
        let default_wlan_id = locator_id(2, "wifi-iface", 0, "default_radio0");
        let wlan_set_id = locator_id(5, "wlan-set", 2, "wlan");
        let before_objs = vec![
            Object {
                id: radio0_id,
                package: 2,
                kind: "wifi-device".into(),
                source: 0,
                selector: Some("radio0".into()),
                flags: 1,
                fields: vec![
                    ("available".into(), FieldValue::Boolean(true)),
                    ("band".into(), FieldValue::Text("2g".into())),
                    (
                        "encryption".into(),
                        FieldValue::List(vec!["none".into(), "psk2".into()]),
                    ),
                ],
            },
            Object {
                id: default_wlan_id,
                package: 2,
                kind: "wifi-iface".into(),
                source: 0,
                selector: Some("default_radio0".into()),
                flags: 0,
                fields: vec![],
            },
            Object {
                id: uplink_id,
                package: 5,
                kind: "port".into(),
                source: 2,
                selector: Some("uplink".into()),
                flags: 1,
                fields: vec![
                    ("available".into(), FieldValue::Boolean(true)),
                    ("tagged".into(), FieldValue::Boolean(true)),
                ],
            },
            Object {
                id: wlan_set_id,
                package: 5,
                kind: "wlan-set".into(),
                source: 2,
                selector: Some("wlan".into()),
                flags: 1,
                fields: vec![(
                    "members".into(),
                    FieldValue::References(vec![default_wlan_id]),
                )],
            },
        ];
        let mut caps_body = [0u8; 35];
        caps_body[0..2].copy_from_slice(&3u16.to_be_bytes());
        caps_body[2..18].copy_from_slice(&boot_id);
        caps_body[18..22].copy_from_slice(&65_536u32.to_be_bytes());
        caps_body[22..26].copy_from_slice(&65_536u32.to_be_bytes());
        caps_body[26..28].copy_from_slice(&300u16.to_be_bytes());
        caps_body[28] = 0x0f;
        caps_body[31..33].copy_from_slice(&512u16.to_be_bytes());
        caps_body[33..35].copy_from_slice(&8192u16.to_be_bytes());
        let caps_decoded = Capabilities::decode(&caps_body).unwrap();
        BaseFixture {
            boot_id,
            caps_body,
            caps_decoded,
            caps_list,
            wlan_set_id,
            before_objs,
        }
    }

    fn make_device(target: OpenwrtTarget) -> Device {
        Device {
            id: "dev1".into(),
            optical_sn: "H3CT00001234".into(),
            cwmp_id: "pending:H3CT00001234".into(),
            omci_adapter: "generic".into(),
            bootstrap_adapter: "none".into(),
            provisioning_adapter: "openwrt-omci".into(),
            openwrt: OpenwrtTargets {
                managed: true,
                target: Some(target),
            },
            resolved_contract: None,
            connection_request: ConnectionRequest::default(),
            items: Vec::new(),
            wifi_cleanup: String::new(),
            wifi_cleanup_reserved: false,
            wifi_preserve: std::collections::BTreeSet::new(),
        }
    }

    fn single_wlan_target() -> OpenwrtTarget {
        let wlan_bid = BusinessId([0xaa; 16]);
        let net_bid = BusinessId([0xbb; 16]);
        OpenwrtTarget {
            wlans: vec![OpenwrtWlan {
                id: wlan_bid,
                band: RadioBand::Ghz2,
                ssid: "TestLab".into(),
                enabled: true,
                broadcast: true,
                security: WlanSecurity::Keyed {
                    mode: WifiSecurity::Wpa2Psk,
                    key: "supersecret".into(),
                },
            }],
            networks: vec![OpenwrtNetwork {
                id: net_bid,
                vid: NonZeroU16::new(4093).unwrap(),
                ports: vec![],
                wlans: vec![wlan_bid],
                classification: vec!["OTHER".into()],
            }],
        }
    }

    #[test]
    fn v0_effect_unknown_halts_without_second_tx_begin() {
        let fix = base_fixture([0x11; 16]);
        let desired = single_wlan_target();
        let device = make_device(desired);
        let pending_file = std::env::temp_dir()
            .join(format!("fttr-omci-eff2-{}.json", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let _ = std::fs::remove_file(&pending_file);

        let mut active_snap = Vec::new();
        let mut received = 0u32;
        let mut tx_begins = 0usize;
        let mut exchange = |req: &[u8]| -> io::Result<Vec<u8>> {
            match req[0] {
                management::CAPS => Ok(fix.caps_body.to_vec()),
                management::SNAP_OPEN => {
                    active_snap = encode_snapshot_doc(
                        fix.boot_id,
                        [0; 16],
                        0,
                        &fix.caps_list,
                        &fix.before_objs,
                        &[],
                    );
                    let mut reply = (active_snap.len() as u32).to_be_bytes().to_vec();
                    reply.extend_from_slice(&Sha256::digest(&active_snap));
                    Ok(reply)
                }
                management::SNAP_READ => {
                    let offset = u32::from_be_bytes(req[18..22].try_into().unwrap()) as usize;
                    let end = (offset + 250).min(active_snap.len());
                    let mut reply = req[18..22].to_vec();
                    reply.extend_from_slice(&active_snap[offset..end]);
                    Ok(reply)
                }
                management::SNAP_CLOSE => Ok(Vec::new()),
                management::TX_BEGIN => {
                    tx_begins += 1;
                    received = 0;
                    Ok(vec![1, 0, 0, 0, 0, 0, 0, 0, 0])
                }
                management::TX_PUT => {
                    received += (req.len() - 22) as u32;
                    let mut out = vec![1, 0, 0];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_PREPARE => {
                    let mut out = vec![3, 0, 0];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_STATUS => Ok(vec![3, 0, 0, 0, 0, 0, 0, 0, 0]),
                management::TX_ADVANCE => {
                    // Simulate uncertain commit outcome (effect=2) during stage advance.
                    let mut out = vec![10, 6, 2];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                _ => panic!("unexpected op {}", req[0]),
            }
        };
        let mut bearer = |_: BearerAction, _: &OpenwrtTarget| -> io::Result<BearerReply> {
            Ok(BearerReply {
                status: "success".into(),
                verified: true,
                pending_cleanup: false,
                bearers: vec![],
                released: vec![],
            })
        };
        let mut sleep = |_: Duration| {};
        let mut new_tx = || Ok([0x45; 16]);
        let mut new_rev = || Ok([0x78; 32]);
        let mut env = Env {
            generation: 7,
            exchange: &mut exchange,
            bearer: &mut bearer,
            sleep: &mut sleep,
            new_tx: &mut new_tx,
            new_rev: &mut new_rev,
        };

        let err = execute_run(&device, "rev-e2", true, 12, &pending_file, &mut env).unwrap_err();
        assert!(err.uncertain);
        assert_eq!(tx_begins, 1);
        let saved = read_pending(&pending_file, &device.optical_sn)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.gate,
            Gate::RecollectRequired {
                settlement: Settlement::ResultUnknown
            }
        );
        let _ = std::fs::remove_file(&pending_file);
    }

    #[test]
    fn v0_boot_id_change_triggers_recollect_and_new_tx() {
        let old_boot = [0x11; 16];
        let new_boot = [0x22; 16];
        let fix = base_fixture(new_boot);
        let desired = OpenwrtTarget {
            wlans: vec![],
            networks: vec![],
        };
        let device = make_device(desired.clone());
        let pending_file = std::env::temp_dir()
            .join(format!("fttr-omci-boot-{}.json", std::process::id()))
            .to_string_lossy()
            .into_owned();
        write_pending(
            &pending_file,
            &Pending {
                transaction: [0x99; 16],
                serial: device.optical_sn.clone(),
                generation: 7,
                boot_id: old_boot,
                revision: "old-rev".into(),
                operation: 1,
                gate: Gate::Pending,
            },
        )
        .unwrap();

        let after_objs = vec![
            fix.before_objs[0].clone(),
            fix.before_objs[2].clone(),
            Object {
                id: fix.wlan_set_id,
                package: 5,
                kind: "wlan-set".into(),
                source: 2,
                selector: Some("wlan".into()),
                flags: 1,
                fields: vec![("members".into(), FieldValue::References(vec![]))],
            },
        ];
        let inv_before = Inventory {
            packages: [
                PackageState::Complete,
                PackageState::Complete,
                PackageState::Complete,
                PackageState::Absent,
            ],
            capabilities: fix.caps_list.clone(),
            objects: fix.before_objs.clone(),
            observations: vec![],
        };
        let compiled = reconcile::compile_plan(&fix.caps_decoded, &inv_before, &desired).unwrap();
        let stage1_obs: Vec<(Id, u8, u8)> = compiled
            .required_checks
            .iter()
            .filter(|&&(s, _, _)| s == 1)
            .map(|&(_, id, c)| (id, c, 0))
            .collect();
        let stage2_obs: Vec<(Id, u8, u8)> = compiled
            .required_checks
            .iter()
            .filter(|&&(s, _, _)| s == 2)
            .map(|&(_, id, c)| (id, c, 0))
            .collect();

        let mut phase = 0u8;
        let mut active_snap = Vec::new();
        let mut received = 0u32;
        let mut new_tx_begun = false;
        let mut exchange = |req: &[u8]| -> io::Result<Vec<u8>> {
            match req[0] {
                management::CAPS => Ok(fix.caps_body.to_vec()),
                management::SNAP_OPEN => {
                    let scope = req[18];
                    let subject: Id = req[19..35].try_into().unwrap();
                    active_snap = if scope == 0 {
                        let objs = if phase == 0 {
                            &fix.before_objs
                        } else {
                            &after_objs
                        };
                        encode_snapshot_doc(new_boot, [0; 16], 0, &fix.caps_list, objs, &[])
                    } else if phase == 1 {
                        encode_snapshot_doc(
                            new_boot,
                            subject,
                            1,
                            &[],
                            &after_objs[..2],
                            &stage1_obs,
                        )
                    } else {
                        encode_snapshot_doc(new_boot, subject, 2, &[], &after_objs, &stage2_obs)
                    };
                    let mut reply = (active_snap.len() as u32).to_be_bytes().to_vec();
                    reply.extend_from_slice(&Sha256::digest(&active_snap));
                    Ok(reply)
                }
                management::SNAP_READ => {
                    let offset = u32::from_be_bytes(req[18..22].try_into().unwrap()) as usize;
                    let end = (offset + 250).min(active_snap.len());
                    let mut reply = req[18..22].to_vec();
                    reply.extend_from_slice(&active_snap[offset..end]);
                    Ok(reply)
                }
                management::SNAP_CLOSE => Ok(Vec::new()),
                management::TX_BEGIN => {
                    assert_eq!(&req[2..18], &[0x55; 16]);
                    let saved = read_pending(&pending_file, &device.optical_sn)
                        .unwrap()
                        .unwrap();
                    assert_eq!(saved.boot_id, new_boot);
                    assert_eq!(saved.transaction, [0x55; 16]);
                    new_tx_begun = true;
                    received = 0;
                    Ok(vec![1, 0, 0, 0, 0, 0, 0, 0, 0])
                }
                management::TX_PUT => {
                    received += (req.len() - 22) as u32;
                    let mut out = vec![1, 0, 0];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_PREPARE => {
                    let mut out = vec![3, 0, 0];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_ADVANCE => {
                    phase = req[18];
                    let state = if phase == 1 { 5 } else { 7 };
                    let mut out = vec![state, 0, 1];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&300u16.to_be_bytes());
                    Ok(out)
                }
                management::TX_STATUS => {
                    // Must NEVER query old tx after boot_id change!
                    assert_eq!(&req[2..18], &[0x55; 16]);
                    let state = match phase {
                        0 => 3,
                        1 => 5,
                        _ => 7,
                    };
                    let mut out = vec![state, 0, u8::from(phase != 0)];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_CONFIRM => {
                    let mut out = vec![8, 0, 1];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                _ => panic!("unexpected op {}", req[0]),
            }
        };
        let mut bearer = |_: BearerAction, _: &OpenwrtTarget| -> io::Result<BearerReply> {
            Ok(BearerReply {
                status: "success".into(),
                verified: true,
                pending_cleanup: false,
                bearers: vec![],
                released: vec![],
            })
        };
        let mut sleep = |_: Duration| {};
        let mut new_tx = || Ok([0x55; 16]);
        let mut new_rev = || Ok([0x88; 32]);
        let mut env = Env {
            generation: 7,
            exchange: &mut exchange,
            bearer: &mut bearer,
            sleep: &mut sleep,
            new_tx: &mut new_tx,
            new_rev: &mut new_rev,
        };
        let result = execute_run(&device, "rev-boot", true, 13, &pending_file, &mut env).unwrap();
        assert!(new_tx_begun);
        assert_eq!(result["result"], "applied");
        assert_eq!(result["readback_verified"], true);
        assert_eq!(result["items"].as_array().unwrap().len(), 0);
        assert!(!std::path::Path::new(&pending_file).exists());
    }

    #[test]
    fn v0_lost_tx_confirm_reply_settled_via_recover_without_claiming_current() {
        let fix = base_fixture([0x11; 16]);
        let desired = OpenwrtTarget {
            wlans: vec![],
            networks: vec![],
        };
        let device = make_device(desired);
        let pending_file = std::env::temp_dir()
            .join(format!("fttr-omci-lostconf-{}.json", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let _ = std::fs::remove_file(&pending_file);

        let after_objs = vec![
            fix.before_objs[0].clone(),
            fix.before_objs[2].clone(),
            Object {
                id: fix.wlan_set_id,
                package: 5,
                kind: "wlan-set".into(),
                source: 2,
                selector: Some("wlan".into()),
                flags: 1,
                fields: vec![("members".into(), FieldValue::References(vec![]))],
            },
        ];
        let inv_before = Inventory {
            packages: [
                PackageState::Complete,
                PackageState::Complete,
                PackageState::Complete,
                PackageState::Absent,
            ],
            capabilities: fix.caps_list.clone(),
            objects: fix.before_objs.clone(),
            observations: vec![],
        };
        let compiled = reconcile::compile_plan(
            &fix.caps_decoded,
            &inv_before,
            &device.openwrt.target.as_ref().unwrap(),
        )
        .unwrap();
        let stage1_obs: Vec<(Id, u8, u8)> = compiled
            .required_checks
            .iter()
            .filter(|&&(s, _, _)| s == 1)
            .map(|&(_, id, c)| (id, c, 0))
            .collect();
        let stage2_obs: Vec<(Id, u8, u8)> = compiled
            .required_checks
            .iter()
            .filter(|&&(s, _, _)| s == 2)
            .map(|&(_, id, c)| (id, c, 0))
            .collect();

        let mut phase = 0u8;
        let mut active_snap = Vec::new();
        let mut received = 0u32;
        let mut confirmed_on_child = false;
        let mut exchange = |req: &[u8]| -> io::Result<Vec<u8>> {
            match req[0] {
                management::CAPS => Ok(fix.caps_body.to_vec()),
                management::SNAP_OPEN => {
                    let scope = req[18];
                    let subject: Id = req[19..35].try_into().unwrap();
                    active_snap = if scope == 0 {
                        let objs = if phase == 0 {
                            &fix.before_objs
                        } else {
                            &after_objs
                        };
                        encode_snapshot_doc(fix.boot_id, [0; 16], 0, &fix.caps_list, objs, &[])
                    } else if phase == 1 {
                        encode_snapshot_doc(
                            fix.boot_id,
                            subject,
                            1,
                            &[],
                            &after_objs[..2],
                            &stage1_obs,
                        )
                    } else {
                        encode_snapshot_doc(fix.boot_id, subject, 2, &[], &after_objs, &stage2_obs)
                    };
                    let mut reply = (active_snap.len() as u32).to_be_bytes().to_vec();
                    reply.extend_from_slice(&Sha256::digest(&active_snap));
                    Ok(reply)
                }
                management::SNAP_READ => {
                    let offset = u32::from_be_bytes(req[18..22].try_into().unwrap()) as usize;
                    let end = (offset + 250).min(active_snap.len());
                    let mut reply = req[18..22].to_vec();
                    reply.extend_from_slice(&active_snap[offset..end]);
                    Ok(reply)
                }
                management::SNAP_CLOSE => Ok(Vec::new()),
                management::TX_BEGIN => {
                    received = 0;
                    Ok(vec![1, 0, 0, 0, 0, 0, 0, 0, 0])
                }
                management::TX_PUT => {
                    received += (req.len() - 22) as u32;
                    let mut out = vec![1, 0, 0];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_PREPARE => {
                    let mut out = vec![3, 0, 0];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_ADVANCE => {
                    phase = req[18];
                    let state = if phase == 1 { 5 } else { 7 };
                    let mut out = vec![state, 0, 1];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&300u16.to_be_bytes());
                    Ok(out)
                }
                management::TX_STATUS => {
                    let state = if confirmed_on_child {
                        8
                    } else {
                        match phase {
                            0 => 3,
                            1 => 5,
                            _ => 7,
                        }
                    };
                    let mut out = vec![state, 0, u8::from(phase != 0)];
                    out.extend_from_slice(&received.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    Ok(out)
                }
                management::TX_CONFIRM => {
                    confirmed_on_child = true;
                    Err(io::ErrorKind::TimedOut.into())
                }
                _ => panic!("unexpected op {}", req[0]),
            }
        };
        let mut bearer = |_: BearerAction, _: &OpenwrtTarget| -> io::Result<BearerReply> {
            Ok(BearerReply {
                status: "success".into(),
                verified: true,
                pending_cleanup: false,
                bearers: vec![],
                released: vec![],
            })
        };
        let mut sleep = |_: Duration| {};
        let mut new_tx = || Ok([0x66; 16]);
        let mut new_rev = || Ok([0x99; 32]);
        let mut env = Env {
            generation: 7,
            exchange: &mut exchange,
            bearer: &mut bearer,
            sleep: &mut sleep,
            new_tx: &mut new_tx,
            new_rev: &mut new_rev,
        };

        let err = execute_run(&device, "rev-lost", true, 14, &pending_file, &mut env).unwrap_err();
        assert!(err.uncertain);
        assert!(std::path::Path::new(&pending_file).exists());

        let rec = recover_with(&pending_file, &device, &mut exchange).unwrap();
        assert_eq!(rec["result"], "recollect_required");
        assert_eq!(rec["settled"], true);
        assert_eq!(rec["settled_matches_current"], false);
        assert_eq!(rec["settlement"], "protocol_confirmed");
        let saved = read_pending(&pending_file, &device.optical_sn)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.gate,
            Gate::RecollectRequired {
                settlement: Settlement::ProtocolConfirmed
            }
        );
        let _ = std::fs::remove_file(&pending_file);
    }

    #[test]
    fn v0_preflight_blocks_when_firewall_references_fttr_wan() {
        let mut fix = base_fixture([0x11; 16]);
        let fttr_wan_id = locator_id(1, "interface", 0, "fttr_wan");
        let fw_id = locator_id(3, "zone", 0, "fttr_lab");
        fix.before_objs.push(Object {
            id: fttr_wan_id,
            package: 1,
            kind: "interface".into(),
            source: 0,
            selector: Some("fttr_wan".into()),
            flags: 0,
            fields: vec![("proto".into(), FieldValue::Text("dhcp".into()))],
        });
        fix.before_objs.push(Object {
            id: fw_id,
            package: 3,
            kind: "zone".into(),
            source: 0,
            selector: Some("fttr_lab".into()),
            flags: 1,
            fields: vec![("network".into(), FieldValue::Reference(fttr_wan_id))],
        });
        let desired = OpenwrtTarget {
            wlans: vec![],
            networks: vec![],
        };
        let device = make_device(desired);
        let pending_file = std::env::temp_dir()
            .join(format!("fttr-omci-fwblock-{}.json", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let _ = std::fs::remove_file(&pending_file);

        let mut active_snap = Vec::new();
        let mut exchange = |req: &[u8]| -> io::Result<Vec<u8>> {
            match req[0] {
                management::CAPS => Ok(fix.caps_body.to_vec()),
                management::SNAP_OPEN => {
                    active_snap = encode_snapshot_doc(
                        fix.boot_id,
                        [0; 16],
                        0,
                        &fix.caps_list,
                        &fix.before_objs,
                        &[],
                    );
                    let mut reply = (active_snap.len() as u32).to_be_bytes().to_vec();
                    reply.extend_from_slice(&Sha256::digest(&active_snap));
                    Ok(reply)
                }
                management::SNAP_READ => {
                    let offset = u32::from_be_bytes(req[18..22].try_into().unwrap()) as usize;
                    let end = (offset + 250).min(active_snap.len());
                    let mut reply = req[18..22].to_vec();
                    reply.extend_from_slice(&active_snap[offset..end]);
                    Ok(reply)
                }
                management::SNAP_CLOSE => Ok(Vec::new()),
                op => panic!("preflight block must not invoke {op}"),
            }
        };
        let mut bearer = |_: BearerAction, _: &OpenwrtTarget| -> io::Result<BearerReply> {
            panic!("preflight block must not touch host bearers")
        };
        let mut sleep = |_: Duration| {};
        let mut new_tx = || Ok([0x77; 16]);
        let mut new_rev = || Ok([0xaa; 32]);
        let mut env = Env {
            generation: 7,
            exchange: &mut exchange,
            bearer: &mut bearer,
            sleep: &mut sleep,
            new_tx: &mut new_tx,
            new_rev: &mut new_rev,
        };
        let res = execute_run(&device, "rev-fw", true, 15, &pending_file, &mut env).unwrap();
        assert_eq!(res["result"], "blocked");
        assert_eq!(res["write_attempted"], false);
        assert_eq!(res["readback_verified"], false);
        let fw_entry = res["checklist"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["selector"] == "fttr_wan")
            .unwrap();
        assert_eq!(fw_entry["referenced_by"], json!(["3.zone:fttr_lab"]));
        assert!(!std::path::Path::new(&pending_file).exists());
    }
}
