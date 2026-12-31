// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Status snapshot and bounded per-ONU `sysfs` counter tracking for ZX279201.
use super::{driver, fpp, optical, runtime};
use crate::{
    controller::{optical_owner::OpticalClient, service, ubus_mib::UBUS_ERROR_INTERNAL},
    ipc::SubDevice,
    platform::openwrt::network,
    pon_engine::{
        ploam::{GponOnu, OnuState},
        PonEngine,
    },
};
use fttr_api::{
    DataPathOffloadStatus, DataPathStatus, MeasurementEvidence, Measurements, OnuIdentity,
    OnuOpticalLoss, OpticalTransceiverStatus, RecentOfflineOnu, StatusReply, SyncStatusReply,
};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{atomic::Ordering, Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const COUNTER_MAX_AGE: Duration = Duration::from_secs(15);
const OFFLINE_TTL: Duration = Duration::from_secs(120);
const OFFLINE_CAPACITY: usize = 128;
const ALARM_MAX_AGE: Duration = Duration::from_secs(2);

#[derive(Default)]
struct OnuHistory {
    offline: BTreeMap<String, (Instant, RecentOfflineOnu)>,
    pending: BTreeMap<u8, OnuOpticalLoss>,
    pending_at: Option<Instant>,
}

impl OnuHistory {
    fn remember(&mut self, now: Instant, onu: &GponOnu, identity: Option<&OnuIdentity>) {
        self.pending.remove(&onu.onu_id);
        self.expire(now);
        let serial = onu.full_sn_str();
        let prior = self.offline.get(&serial).map(|(_, row)| row);
        let model = identity
            .and_then(|i| i.equipment_id.clone())
            .or_else(|| prior.map(|row| row.model.clone()))
            .unwrap_or_else(|| onu.model.clone());
        let firmware_version = identity
            .filter(|i| !i.software_images.is_empty())
            .map(|i| i.software_images.join("; "))
            .or_else(|| prior.map(|row| row.firmware_version.clone()))
            .unwrap_or_else(|| onu.firmware_version.clone());
        self.offline.insert(
            serial.clone(),
            (
                now,
                RecentOfflineOnu {
                    serial_number: serial,
                    last_onu_id: onu.onu_id,
                    vendor: onu.vendor_str(),
                    model,
                    firmware_version,
                    offline_seconds: 0,
                },
            ),
        );
        if self.offline.len() > OFFLINE_CAPACITY {
            if let Some(oldest) = self
                .offline
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(serial, _)| serial.clone())
            {
                self.offline.remove(&oldest);
            }
        }
    }

    fn expire(&mut self, now: Instant) {
        self.offline
            .retain(|_, (at, _)| now.saturating_duration_since(*at) < OFFLINE_TTL);
    }

    fn recent_offline(&mut self, now: Instant, onus: &[GponOnu]) -> Vec<RecentOfflineOnu> {
        self.expire(now);
        let live: std::collections::BTreeSet<_> = onus
            .iter()
            .filter(|onu| onu.state == OnuState::O5Operation)
            .map(GponOnu::full_sn_str)
            .collect();
        let mut rows: Vec<_> = self
            .offline
            .iter()
            .filter(|(serial, _)| !live.contains(*serial))
            .map(|(_, (at, row))| {
                (
                    at,
                    RecentOfflineOnu {
                        offline_seconds: now.saturating_duration_since(*at).as_secs() as u32,
                        ..row.clone()
                    },
                )
            })
            .collect();
        rows.sort_by_key(|(at, _)| std::cmp::Reverse(**at));
        rows.into_iter().map(|(_, row)| row).collect()
    }
}

fn onu_history() -> &'static Mutex<OnuHistory> {
    static HISTORY: OnceLock<Mutex<OnuHistory>> = OnceLock::new();
    HISTORY.get_or_init(Mutex::default)
}

pub(super) fn record_pending_loss(now: Instant, pending: BTreeMap<u8, OnuOpticalLoss>) {
    let mut history = onu_history().lock().unwrap_or_else(|e| e.into_inner());
    history.pending = pending;
    history.pending_at = Some(now);
}

pub(super) fn mark_offline(engine: &mut PonEngine, id: u8, services: &service::States) {
    let mut identity = None;
    if let Some(onu) = engine
        .active_onus
        .iter()
        .find(|onu| onu.onu_id == id && onu.state == OnuState::O5Operation)
    {
        identity = services
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .and_then(|state| state.identity.clone());
        onu_history()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remember(Instant::now(), onu, identity.as_ref());
    }
    engine.mark_offline(id, identity.as_ref());
}

#[derive(Clone, Debug)]
struct PortCounters {
    at: Instant,
    epoch: u64,
    tx: Option<u64>,
    rx: Option<u64>,
    tx_kbps: Option<f64>,
    rx_kbps: Option<f64>,
    measurements: Measurements,
}

#[derive(Default)]
struct CounterCache {
    ports: BTreeMap<u8, PortCounters>,
}

fn counter_cache() -> &'static Mutex<Arc<CounterCache>> {
    static CACHE: OnceLock<Mutex<Arc<CounterCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Arc::default()))
}

fn read_sysfs_counter(path: &Path) -> (Option<u64>, MeasurementEvidence) {
    match fs::read_to_string(path) {
        Ok(text) => match text.trim().parse::<u64>() {
            Ok(val) => (
                Some(val),
                MeasurementEvidence::observed("Linux sysfs", "bytes", val.to_string()),
            ),
            Err(_) => (
                None,
                MeasurementEvidence::unavailable("Linux sysfs", "bytes", "counter_parse_error"),
            ),
        },
        Err(_) => (
            None,
            MeasurementEvidence::unavailable("Linux sysfs", "bytes", "interface_absent"),
        ),
    }
}

fn counter_rate_kbps(
    prev: Option<(Instant, Option<u64>)>,
    cur: Option<u64>,
    now: Instant,
) -> Option<f64> {
    let (prev_at, prev_val) = prev?;
    let prev_val = prev_val?;
    let cur_val = cur?;
    let elapsed = now.checked_duration_since(prev_at)?.as_secs_f64();
    if elapsed <= 0.0 || cur_val < prev_val {
        return None;
    }
    Some(((cur_val - prev_val) as f64 * 8.0) / (elapsed * 1000.0))
}

/// Sample `sysfs` counters for active ONU ports on the existing OLT loop thread.
pub(super) fn refresh_counters(published: &BTreeMap<u8, u64>) {
    let Ok(driver) = driver::selected() else {
        return;
    };
    if !(driver.downstream)().nni_present() {
        clear_all();
        return;
    }
    let now = Instant::now();
    let prev_map = counter_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .ports
        .clone();
    let mut next_ports = BTreeMap::new();
    for (&id, &epoch) in published {
        let Some(iface) = driver.resources.interface(id) else {
            continue;
        };
        let base = Path::new("/sys/class/net").join(iface).join("statistics");
        let (tx, tx_ev) = read_sysfs_counter(&base.join("tx_bytes"));
        let (rx, rx_ev) = read_sysfs_counter(&base.join("rx_bytes"));
        let prev = prev_map.get(&id).filter(|p| p.epoch == epoch);
        let tx_kbps = counter_rate_kbps(prev.map(|p| (p.at, p.tx)), tx, now);
        let rx_kbps = counter_rate_kbps(prev.map(|p| (p.at, p.rx)), rx, now);
        let mut measurements = Measurements::new();
        measurements.insert("tx_bytes".into(), tx_ev);
        measurements.insert("rx_bytes".into(), rx_ev);
        if let Some(rate) = tx_kbps {
            measurements.insert(
                "current_tx_kbps".into(),
                MeasurementEvidence::observed("Linux sysfs delta", "kbps", format!("{rate:.2}")),
            );
        } else {
            measurements.insert(
                "current_tx_kbps".into(),
                MeasurementEvidence::unavailable(
                    "Linux sysfs delta",
                    "kbps",
                    "requires_two_monotonic_samples",
                ),
            );
        }
        if let Some(rate) = rx_kbps {
            measurements.insert(
                "current_rx_kbps".into(),
                MeasurementEvidence::observed("Linux sysfs delta", "kbps", format!("{rate:.2}")),
            );
        } else {
            measurements.insert(
                "current_rx_kbps".into(),
                MeasurementEvidence::unavailable(
                    "Linux sysfs delta",
                    "kbps",
                    "requires_two_monotonic_samples",
                ),
            );
        }
        next_ports.insert(
            id,
            PortCounters {
                at: now,
                epoch,
                tx,
                rx,
                tx_kbps,
                rx_kbps,
                measurements,
            },
        );
    }
    *counter_cache().lock().unwrap_or_else(|e| e.into_inner()) =
        Arc::new(CounterCache { ports: next_ports });
}

pub(super) fn clear_port(onu_id: u8) {
    let mut slot = counter_cache().lock().unwrap_or_else(|e| e.into_inner());
    if slot.ports.contains_key(&onu_id) {
        let mut next = slot.ports.clone();
        next.remove(&onu_id);
        *slot = Arc::new(CounterCache { ports: next });
    }
}

pub(super) fn clear_all() {
    *counter_cache().lock().unwrap_or_else(|e| e.into_inner()) = Arc::default();
}

pub(super) fn snapshot(
    optics: &OpticalClient,
    pon_engine: &Mutex<PonEngine>,
    devices: &Mutex<Vec<SubDevice>>,
    services: &service::States,
    provisioning: SyncStatusReply,
) -> Result<StatusReply, i32> {
    let driver = driver::selected().map_err(|_| UBUS_ERROR_INTERNAL)?;
    let downstream = (driver.downstream)();
    let calibration = optical::application();
    let (measurements, measurement_evidence) = optical::snapshot_ddm_evidence();
    let cached_ports = Arc::clone(&counter_cache().lock().unwrap_or_else(|e| e.into_inner()));
    let devices = devices.lock().map_err(|_| UBUS_ERROR_INTERNAL)?;
    let engine = pon_engine.lock().map_err(|_| UBUS_ERROR_INTERNAL)?;
    let o5_mask: u32 = engine
        .active_onus
        .iter()
        .filter(|onu| onu.state == OnuState::O5Operation && onu.onu_id < 32)
        .fold(0u32, |mask, onu| mask | (1u32 << onu.onu_id));
    let ready = optics.hardware_ready.load(Ordering::Acquire);
    let diag = runtime::runtime_diagnostics();
    // Nominal rates, not a PHY measurement; GPON is also the offline default.
    let (phy_down, phy_up) = runtime::selected_mode()
        .unwrap_or(super::profile::PonMode::Gpon)
        .rates();
    let tx_enabled = diag.as_ref().map(|d| d.laser_on);
    let offload = DataPathOffloadStatus::default();
    let has_vports = downstream.nni_present();

    let (pending, offline) = {
        let mut history = onu_history().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let pending = history
            .pending_at
            .filter(|at| now.saturating_duration_since(*at) <= ALARM_MAX_AGE)
            .map(|_| history.pending.clone())
            .unwrap_or_default();
        (pending, history.recent_offline(now, &engine.active_onus))
    };
    let mut reply = crate::platform::status::snapshot(
        &engine,
        services,
        (&devices, provisioning),
        crate::platform::status::Hardware {
            downstream: network::status(),
            supports_pinning: true,
            ranging_source: |_| "ZX279201 GPON PLOAMu ranging EqD".into(),
            has_pon_mac_fec: false,
            onu_us_fec: BTreeMap::new(),
            data_path: &|id, _serial, inventory| {
                let per_onu_iface = driver.resources.interface(id);
                let aggregate_iface = downstream.aggregate_interface();
                let iface = per_onu_iface.or(aggregate_iface).unwrap_or("unmapped");
                let port = per_onu_iface.and_then(|_| {
                    cached_ports
                        .ports
                        .get(&id)
                        .filter(|p| p.at.elapsed() <= COUNTER_MAX_AGE)
                });
                let mut port_measurements =
                    port.map(|p| p.measurements.clone()).unwrap_or_default();
                if let Some(p) = port {
                    let age_secs = p.at.elapsed().as_secs();
                    for item in port_measurements.values_mut() {
                        if item.raw.is_some() {
                            item.age_seconds = Some(age_secs);
                        }
                    }
                } else if per_onu_iface.is_none() && aggregate_iface.is_some() {
                    // ZWRT has one shared fttr0 NNI; mark scope so topology
                    // does not flag all ONUs as port_conflict, and keep
                    // aggregate kernel counters unavailable as per-ONU evidence.
                    port_measurements.insert(
                        "interface_scope".into(),
                        MeasurementEvidence::observed("ZWRT aggregate NNI", "scope", "shared_nni"),
                    );
                    for name in ["tx_bytes", "rx_bytes"] {
                        port_measurements.insert(
                            name.into(),
                            MeasurementEvidence::unavailable(
                                "ZWRT fttr0 aggregate sysfs",
                                "bytes",
                                "no_per_gem_counters",
                            ),
                        );
                    }
                    for name in ["current_tx_kbps", "current_rx_kbps"] {
                        port_measurements.insert(
                            name.into(),
                            MeasurementEvidence::unavailable(
                                "ZWRT fttr0 aggregate sysfs delta",
                                "kbps",
                                "no_per_gem_counters",
                            ),
                        );
                    }
                } else {
                    for name in ["tx_bytes", "rx_bytes"] {
                        port_measurements.insert(
                            name.into(),
                            MeasurementEvidence::unavailable(
                                "Linux sysfs",
                                "bytes",
                                if has_vports {
                                    "sample_pending"
                                } else {
                                    "nni_absent"
                                },
                            ),
                        );
                    }
                    for name in ["current_tx_kbps", "current_rx_kbps"] {
                        port_measurements.insert(
                            name.into(),
                            MeasurementEvidence::unavailable(
                                "Linux sysfs delta",
                                "kbps",
                                "sample_pending",
                            ),
                        );
                    }
                }
                let o5_confirmed = id < 32 && (o5_mask & (1u32 << id)) != 0;
                let forwarding_verified = per_onu_iface.or(aggregate_iface).and_then(|iface| {
                    has_vports.then(|| {
                        o5_confirmed
                            && !pending.contains_key(&id)
                            && downstream.is_owned_port(iface, id)
                            && fs::read_to_string(format!("/sys/class/net/{iface}/carrier"))
                                .is_ok_and(|value| value.trim() == "1")
                    })
                });
                DataPathStatus {
                    interface: iface.to_owned(),
                    gem_ports: Some(vec![fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(id)]),
                    vlan_id: per_onu_iface.map(|_| downstream.gem_vid(id)),
                    onu_inventory: inventory,
                    tx_bytes: port.and_then(|p| p.tx),
                    rx_bytes: port.and_then(|p| p.rx),
                    current_tx_kbps: port.and_then(|p| p.tx_kbps),
                    current_rx_kbps: port.and_then(|p| p.rx_kbps),
                    olt_channel_gem: Some(u16::from(id)),
                    forwarding_verified,
                    offload: offload.clone(),
                    measurements: port_measurements,
                }
            },
            fpga_status: if ready {
                "ready".into()
            } else {
                "not_ready".into()
            },
            olt_hardware_type: Some("zx279201".into()),
            olt_hardware_label: Some("ZTE ZX279201 GPON mini-OLT".into()),
            pon_mac: Some(crate::controller::pon_mac::snapshot()),
            optical_transceiver: OpticalTransceiverStatus {
                calibration_sha256: calibration.sha256,
                calibration_applied: calibration.applied,
                model: "UX3326".into(),
                wavelength_tx_nm: 1490,
                wavelength_rx_nm: 1310,
                phy_rate_downlink_gbps: phy_down,
                phy_rate_uplink_gbps: phy_up,
                tx_power_dbm: measurements[3],
                laser_bias_current_ma: measurements[2],
                temperature_celsius: measurements[0],
                vcc_voltage: measurements[1],
                tx_enabled,
                measurements: measurement_evidence,
            },
            npu: None,
        },
    );
    reply
        .sub_gateways
        .retain(|onu| onu.state == OnuState::O5Operation);
    for onu in &mut reply.sub_gateways {
        onu.optical_loss_pending = pending.get(&onu.onu_id).copied();
    }
    reply.recent_offline_onus = Some(offline);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_history_survives_slot_reuse_and_hides_on_same_serial_rejoin() {
        let mut history = OnuHistory::default();
        let now = Instant::now();
        let first = GponOnu::new(0, *b"TEST", [1; 4]);
        let mut peer = GponOnu::new(0, *b"TEST", [2; 4]);
        peer.state = OnuState::O5Operation;
        history.remember(
            now,
            &first,
            Some(&OnuIdentity {
                equipment_id: Some("Test model".into()),
                ..Default::default()
            }),
        );
        let later = now + Duration::from_secs(3);
        let rows = history.recent_offline(later, &[peer.clone()]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].serial_number, first.full_sn_str());
        assert_eq!((rows[0].last_onu_id, rows[0].offline_seconds), (0, 3));
        assert_eq!(rows[0].model, "Test model");

        let mut first = first;
        first.onu_id = 1;
        first.state = OnuState::O5Operation;
        assert!(history
            .recent_offline(later, &[first.clone(), peer])
            .is_empty());

        // A short-lived epoch that never completed identity collection retains
        // the last known model without carrying forward live service fields.
        history.remember(later, &first, None);
        let rows = history.recent_offline(later, &[]);
        assert_eq!(
            (rows[0].model.as_str(), rows[0].last_onu_id),
            ("Test model", 1)
        );
        assert!(history.recent_offline(later + OFFLINE_TTL, &[]).is_empty());
    }

    #[test]
    fn counter_rate_handles_monotonic_reset_and_zero_elapsed() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(5);

        let rate = counter_rate_kbps(Some((t0, Some(1000))), Some(63_500), t1).unwrap();
        assert!((rate - 100.0).abs() < 1e-6, "rate={rate}");

        assert_eq!(
            counter_rate_kbps(Some((t0, Some(2000))), Some(1000), t1),
            None
        );
        assert_eq!(
            counter_rate_kbps(Some((t0, Some(1000))), Some(2000), t0),
            None
        );
        assert_eq!(counter_rate_kbps(None, Some(2000), t1), None);
        assert_eq!(counter_rate_kbps(Some((t0, None)), Some(2000), t1), None);
    }
}
