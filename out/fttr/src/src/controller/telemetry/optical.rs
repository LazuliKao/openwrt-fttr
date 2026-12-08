//! Read-only CWMP optical transceiver sampler.
//!
//! Some ONUs expose optical power through TR-069 but report an all-zero ANI-G
//! (ME 263) over OMCI. A model module can declare a CWMP source for those
//! devices; this sampler reads it at a slow cadence without holding the OMCI
//! lock and caches the last good value for the telemetry snapshot.
use crate::{cwmp::transport::Command, runtime};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(120);
const MAX_AGE: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub(crate) struct Sample {
    pub rx: f64,
    pub tx: f64,
    pub raw_rx: String,
    pub raw_tx: String,
    at: Instant,
}

fn samples() -> &'static Mutex<BTreeMap<String, Sample>> {
    static SAMPLES: OnceLock<Mutex<BTreeMap<String, Sample>>> = OnceLock::new();
    SAMPLES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Last good sample for an optical serial, if it is still recent.
impl Sample {
    pub(crate) fn age_seconds(&self) -> u64 {
        self.at.elapsed().as_secs()
    }
}

pub(crate) fn sample(serial: &str) -> Option<Sample> {
    let guard = samples().lock().ok()?;
    guard
        .get(serial)
        .filter(|s| s.at.elapsed() < MAX_AGE)
        .cloned()
}

fn store(serial: &str, sample: Sample) {
    if let Ok(mut guard) = samples().lock() {
        guard.insert(serial.to_owned(), sample);
    }
}

/// SFF-8472 optical power is reported in units of 0.1 µW by some iHGU models.
fn dbm(value: &str) -> Option<f64> {
    let raw = value.trim().parse::<f64>().ok()?;
    (raw > 0.0).then(|| 10.0 * (raw / 10_000.0).log10())
}

struct State {
    cwmp_id: String,
    task: Option<u64>,
    last_try: Instant,
}

impl State {
    fn new(cwmp_id: String) -> Self {
        Self {
            cwmp_id,
            task: None,
            last_try: Instant::now() - INTERVAL,
        }
    }
}

pub(crate) fn start() {
    // Telemetry starts once per ONU; the CWMP sampler is global.
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    runtime::spawn_service("CWMP optical telemetry", async move {
        let mut states = BTreeMap::new();
        while !runtime::is_stopping() {
            let work = runtime::spawn_blocking(move || cycle(states));
            let Ok((returned, _)) = work.await else {
                return;
            };
            states = returned;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

/// A child's CWMP id is learned from a real Inform, not stored in UCI.
fn registered_device(serial: &str) -> Option<String> {
    let reply = crate::acs::transact(Command::Devices);
    reply["devices"]
        .as_object()?
        .keys()
        .find_map(|id| id.to_ascii_uppercase().contains(serial).then(|| id.clone()))
}

fn cycle(mut states: BTreeMap<String, State>) -> (BTreeMap<String, State>, ()) {
    let Ok(config) = crate::provisioning::load_config() else {
        eprintln!("[optical] UCI configuration unavailable");
        return (states, ());
    };
    let mut active = BTreeSet::new();
    for device in &config.devices {
        let Some((rx, tx)) = crate::devices::cwmp_optical_source(&device.provisioning_adapter)
        else {
            continue;
        };
        let serial = device.optical_sn.to_ascii_uppercase();
        if serial.is_empty() {
            continue;
        }
        let Some(cwmp_id) = registered_device(&serial) else {
            continue;
        };
        active.insert(serial.clone());
        let state = states
            .entry(serial.clone())
            .or_insert_with(|| State::new(cwmp_id.clone()));
        if state.cwmp_id != cwmp_id {
            *state = State::new(cwmp_id.clone());
        }
        if let Some(id) = state.task {
            let reply = crate::acs::transact(Command::Task { id });
            match reply["state"].as_str() {
                Some("queued" | "sent") => continue,
                Some("completed") => {
                    state.task = None;
                    if let Some(rows) = reply.result().rows() {
                        let mut raw_rx = None;
                        let mut raw_tx = None;
                        for row in rows {
                            let name = row["name"].as_str().unwrap_or("");
                            let value = row["value"].as_str().unwrap_or("");
                            if name == rx {
                                raw_rx = Some(value.to_owned());
                            } else if name == tx {
                                raw_tx = Some(value.to_owned());
                            }
                        }
                        if let (Some(raw_rx), Some(raw_tx), Some(rx_dbm), Some(tx_dbm)) = (
                            raw_rx.clone(),
                            raw_tx.clone(),
                            raw_rx.as_deref().and_then(dbm),
                            raw_tx.as_deref().and_then(dbm),
                        ) {
                            store(
                                &serial,
                                Sample {
                                    rx: rx_dbm,
                                    tx: tx_dbm,
                                    raw_rx,
                                    raw_tx,
                                    at: Instant::now(),
                                },
                            );
                        }
                    }
                }
                _ => state.task = None,
            }
        }
        if state.last_try.elapsed() >= INTERVAL {
            state.last_try = Instant::now();
            let reply = crate::acs::transact(Command::queue(
                &cwmp_id,
                "GetParameterValues",
                json!({"names": [rx, tx]}),
            ));
            state.task = reply["id"].as_u64();
            if state.task.is_none() {
                eprintln!(
                    "[optical] cannot queue CWMP read: {}",
                    reply["error"].as_str().unwrap_or("no task id")
                );
            }
        }
    }
    states.retain(|serial, _| active.contains(serial));
    (states, ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sff_8472_tenths_of_microwatt_convert_to_dbm() {
        // Given the raw values reported by the ONU's CWMP transceiver object.
        // When converting the SFF-8472 0.1 uW scale.
        // Then the result matches the optical module reading (~-14.4 / +2.2 dBm).
        assert!((dbm("365").unwrap() - (-14.38)).abs() < 0.02);
        assert!((dbm("16710").unwrap() - 2.23).abs() < 0.02);
    }

    #[test]
    fn non_positive_or_malformed_readings_are_not_measurements() {
        assert_eq!(dbm("0"), None);
        assert_eq!(dbm("-1"), None);
        assert_eq!(dbm("n/a"), None);
    }

    #[test]
    fn stale_samples_are_never_published() {
        let guard = samples();
        guard.lock().unwrap().clear();
        guard.lock().unwrap().insert(
            "UMZQ00000099".into(),
            Sample {
                rx: -14.0,
                tx: 2.0,
                raw_rx: "365".into(),
                raw_tx: "16710".into(),
                at: Instant::now() - MAX_AGE - Duration::from_secs(1),
            },
        );
        assert!(sample("UMZQ00000099").is_none());
        guard.lock().unwrap().clear();
    }
}
