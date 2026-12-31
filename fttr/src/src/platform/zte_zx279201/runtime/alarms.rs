// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

use super::super::status;
use super::{OnuState, Zx201Runtime};
use fttr_api::OnuOpticalLoss;
use std::{
    collections::BTreeMap,
    io,
    time::{Duration, Instant},
};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const LOSS_SAMPLES: u8 = 5;

pub(super) struct OnuAlarms {
    trace: bool,
    retire: bool,
    next: Instant,
    loss: LossMonitor,
}

impl OnuAlarms {
    pub(super) fn from_env() -> Self {
        Self {
            trace: std::env::var_os("FTTR_ZTE_ONU_ALARM_TRACE").is_some_and(|v| v == "1"),
            retire: std::env::var_os("FTTR_ZTE_ONU_ALARM_RETIRE").is_some_and(|v| v == "1"),
            next: Instant::now(),
            loss: LossMonitor::default(),
        }
    }

    pub(super) fn poll(
        &mut self,
        rt: &Zx201Runtime,
        now: Instant,
        tx_active: bool,
        published: &BTreeMap<u8, u64>,
    ) -> bool {
        if !tx_active {
            if !self.loss.0.is_empty() {
                self.loss = LossMonitor::default();
                status::record_pending_loss(now, BTreeMap::new());
            }
            return false;
        }
        if now < self.next {
            return false;
        }
        if now.duration_since(self.next) > SAMPLE_INTERVAL {
            self.loss.break_streaks();
        }
        self.next = now + SAMPLE_INTERVAL;
        let samples = match rt.sample_onu_alarms() {
            Ok(samples) => samples,
            Err(err) => {
                self.loss.break_streaks();
                status::record_pending_loss(now, BTreeMap::new());
                eprintln!("zte-zx279201: URX alarm sampling failed: {err}");
                return false;
            }
        };
        if self.trace {
            for ((id, epoch), sample) in &samples {
                match sample {
                    Ok(raw) => eprintln!("zte-zx279201: URX alarm onu={id} epoch={epoch} raw=0x{raw:08x} losi={} lofi={}", raw & 1 != 0, raw & 2 != 0),
                    Err(err) => eprintln!("zte-zx279201: URX alarm read failed onu={id} epoch={epoch}: {err}"),
                }
            }
        }
        let lost = self.loss.observe(&samples);
        status::record_pending_loss(now, self.loss.pending_for(published));
        if !self.retire || lost.is_empty() {
            return false;
        }
        rt.retire_optical_alarm_slots(&lost).unwrap_or_else(|err| {
            eprintln!("zte-zx279201: URX alarm retirement failed: {err}");
            false
        })
    }
}

type AlarmSamples = BTreeMap<(u8, u64), Result<u32, String>>;

#[derive(Default)]
struct LossMonitor(BTreeMap<(u8, u64), [Option<u8>; 2]>);

impl LossMonitor {
    fn pending_for(&self, published: &BTreeMap<u8, u64>) -> BTreeMap<u8, OnuOpticalLoss> {
        self.0
            .iter()
            .filter(|((id, epoch), _)| published.get(id) == Some(epoch))
            .filter_map(|(&(id, _), &[losi, lofi])| {
                let losi = losi.is_some_and(|n| n > 0);
                let lofi = lofi.is_some_and(|n| n > 0);
                (losi || lofi).then_some((id, OnuOpticalLoss { losi, lofi }))
            })
            .collect()
    }

    fn break_streaks(&mut self) {
        for streaks in self.0.values_mut() {
            for count in streaks.iter_mut().flatten() {
                *count = 0;
            }
        }
    }

    fn observe(&mut self, samples: &AlarmSamples) -> Vec<(u8, u64)> {
        self.0.retain(|key, _| samples.contains_key(key));
        let mut lost = Vec::new();
        for (&key, sample) in samples {
            let streaks = self.0.entry(key).or_default();
            for (bit, count) in streaks.iter_mut().enumerate() {
                match sample {
                    // Wait for a clear sample in this epoch before trusting a bit:
                    // the table is indexed by ONU-ID, not registration epoch.
                    Ok(raw) if raw & (1 << bit) == 0 => *count = Some(0),
                    Ok(_) => {
                        if let Some(count) = count {
                            *count = count.saturating_add(1);
                        }
                    }
                    Err(_) => *count = count.map(|_| 0),
                }
            }
            if streaks.iter().flatten().any(|&count| count >= LOSS_SAMPLES) {
                lost.push(key);
            }
        }
        lost
    }
}

impl Zx201Runtime {
    pub(super) fn sample_onu_alarms(&self) -> io::Result<AlarmSamples> {
        let _hw_guard = self
            .hw_lock
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 hardware lock poisoned"))?;
        if !self
            .state
            .lock()
            .map_err(|_| io::Error::other("zte-zx279201 state lock poisoned"))?
            .laser_on
        {
            return Ok(BTreeMap::new());
        }
        Ok(self
            .active_slots()?
            .into_iter()
            .filter(|slot| slot.state == OnuState::O5Operation)
            .map(|slot| {
                (
                    (slot.onu_id, slot.epoch),
                    self.hw
                        .read_onu_alarm_word(slot.onu_id)
                        .map_err(|err| err.to_string()),
                )
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_requires_a_clear_baseline_and_consecutive_reads_of_the_same_bit() {
        let mut monitor = LossMonitor::default();
        let target = (0, 4);
        let peer = (1, 2);
        let sample = |raw| BTreeMap::from([(target, raw), (peer, Ok(0))]);
        for _ in 0..LOSS_SAMPLES {
            assert!(monitor.observe(&sample(Ok(0x42))).is_empty());
        }
        let published = BTreeMap::from([target, peer]);
        assert!(monitor.pending_for(&published).is_empty());
        monitor.observe(&sample(Ok(0x40)));
        assert!(monitor.observe(&sample(Ok(0x42))).is_empty());
        let pending = monitor.pending_for(&published);
        assert_eq!(pending.len(), 1);
        assert!(pending[&target.0].lofi && !pending[&target.0].losi);
        assert!(monitor
            .pending_for(&BTreeMap::from([(target.0, target.1 + 1)]))
            .is_empty());
        for bit in [1, 2, 1, 2, 1, 2] {
            assert!(monitor.observe(&sample(Ok(bit))).is_empty());
        }
        assert!(monitor
            .observe(&sample(Err("URX timeout".into())))
            .is_empty());
        assert!(monitor.pending_for(&published).is_empty());
        for _ in 1..LOSS_SAMPLES {
            assert!(monitor.observe(&sample(Ok(0x42))).is_empty());
        }
        assert_eq!(monitor.observe(&sample(Ok(0x42))), vec![target]);
        let reused = (target.0, target.1 + 1);
        for _ in 0..LOSS_SAMPLES {
            assert!(monitor
                .observe(&BTreeMap::from([(reused, Ok(0x42))]))
                .is_empty());
        }
    }
}
