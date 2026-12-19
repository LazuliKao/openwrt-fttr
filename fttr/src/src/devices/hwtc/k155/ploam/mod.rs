//! Experimental V152-derived private PLOAM, scoped to a K155 registration.
//! RX conversion follows the V152 OLT firmware; other fields remain unverified.
use crate::pon_engine::ploam::PloamFrame;
use std::time::{Duration, Instant};

pub(super) mod codec;
pub(crate) mod manager;
#[cfg(any(
    test,
    all(feature = "diagnostics", feature = "platform-fiberhome-an4475-g2")
))]
mod recy;
#[cfg(all(feature = "diagnostics", feature = "platform-fiberhome-an4475-g2"))]
mod recy_probe;

const TIMEOUT: Duration = Duration::from_secs(3);
const REFRESH: Duration = Duration::from_secs(60);

/// Return true if `id` is a private/FMCI PLOAM message ID kept out of raw logs.
pub(crate) fn is_private_message_id(id: u8) -> bool {
    matches!(id, 0xee | 0xf0..=0xf4)
}

#[derive(Clone, Default)]
pub(crate) struct PrivateInfo {
    capability_bits: Option<u8>,
    samples: [Option<(Vec<u8>, Instant)>; 3],
}

impl PrivateInfo {
    pub fn snapshot(&self, now: Instant) -> fttr_api::K155ExtendedInfo {
        let sample = |index: usize| {
            self.samples[index]
                .as_ref()
                .map(|(bytes, at)| fttr_api::ExtendedInfoSample {
                    raw_hex: bytes.iter().map(|b| format!("{b:02X}")).collect(),
                    age_seconds: now
                        .saturating_duration_since(*at)
                        .as_secs()
                        .min(u32::MAX as u64) as u32,
                })
        };
        fttr_api::K155ExtendedInfo {
            capability_bits: self.capability_bits,
            rx_power: sample(0),
            rx_power_dbm: self.samples[0]
                .as_ref()
                .and_then(|(b, _)| decode_rx_power(b)),
            equipment_id: sample(1),
            equipment_id_text: self.samples[1].as_ref().and_then(|(b, _)| {
                let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                let text = std::str::from_utf8(&b[..end]).ok()?;
                (!text.is_empty() && text.chars().all(|c| !c.is_control())).then(|| text.to_owned())
            }),
            optical_thresholds: sample(2),
        }
    }
}

// V152 libfttr_ap_manage.so sub_9958: u16 BE sample, five BE IEEE-754
// coefficients (x^4 through x^0), and a 32-bit nonzero calibration flag.
fn decode_rx_power(bytes: &[u8]) -> Option<f64> {
    if bytes.len() != 28 {
        return None;
    }
    let x = f64::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let power = if bytes[..4].iter().any(|&v| v != 0) {
        let mut value = 0.0;
        for chunk in bytes[6..26].chunks_exact(4) {
            let coefficient = f32::from_be_bytes(chunk.try_into().ok()?) as f64;
            if !coefficient.is_finite() {
                return None;
            }
            value = value * x + coefficient;
        }
        value
    } else {
        x
    };
    if !power.is_finite() || power <= 0.0 {
        return None;
    }
    let dbm = 10.0 * (power / 10_000.0).log10();
    dbm.is_finite().then_some(dbm)
}

pub(crate) struct Session {
    pub generation: u64,
    id: u8,
    next_fragment: u8,
    last_tx: Instant,
    started: Instant,
    ability: [u8; 48],
    fragments: u8,
    peer: Option<u8>,
    remaining: u8,
    sequence: u8,
    request: Option<(u8, Instant)>,
    response: [u8; 56],
    received: u64,
    length: Option<usize>,
    ability_timeout_reported: bool,
    failed: bool,
    info: PrivateInfo,
    refresh_at: Instant,
    fmci: Option<super::fmci::Session>,
    #[cfg(all(feature = "diagnostics", feature = "platform-fiberhome-an4475-g2"))]
    recy: Option<recy_probe::Attempt>,
}

impl Session {
    pub fn new(id: u8, generation: u64, now: Instant) -> Self {
        Self {
            generation,
            id,
            next_fragment: 0,
            last_tx: now - Duration::from_secs(1),
            started: now,
            ability: [0; 48],
            fragments: 0,
            peer: None,
            remaining: 0,
            sequence: 0,
            request: None,
            response: [0; 56],
            received: 0,
            length: None,
            ability_timeout_reported: false,
            failed: false,
            info: PrivateInfo::default(),
            refresh_at: now + REFRESH,
            fmci: None,
            #[cfg(all(feature = "diagnostics", feature = "platform-fiberhome-an4475-g2"))]
            recy: None,
        }
    }

    pub fn with_registration(id: u8, generation: u64, serial: &[u8; 8], now: Instant) -> Self {
        let mut session = Self::new(id, generation, now);
        match super::fmci::load(id, serial, now) {
            Ok(fmci) => session.fmci = fmci,
            Err(error) => eprintln!("[-] ONU {id} K155 FMCI key configuration rejected: {error}"),
        }
        session
    }

    pub fn send_failed(&mut self) {
        self.failed = true;
    }

    pub fn info(&self) -> PrivateInfo {
        self.info.clone()
    }

    pub fn next(&mut self, now: Instant) -> Option<PloamFrame> {
        if self.failed {
            return None;
        }
        if now.duration_since(self.last_tx) < Duration::from_millis(50) {
            return None;
        }
        if let Some(frame) = self.fmci.as_mut().and_then(|fmci| fmci.next(now)) {
            self.last_tx = now;
            return Some(frame);
        }
        #[cfg(all(feature = "diagnostics", feature = "platform-fiberhome-an4475-g2"))]
        if let Some(attempt) = self.recy.as_mut().filter(|a| a.running()) {
            if let Some(frame) = attempt.next(now, self.id) {
                self.last_tx = now;
                return Some(frame);
            }
            return None;
        }
        if self.next_fragment < 6 {
            let mut ability = [0u8; 48];
            // The only implemented operations are the three read requests. No distance write.
            ability[..14].copy_from_slice(&[12, 0, 0, 1, 1, 12, 7, 0, 0, 0, 0, 0, 0, 0]);
            let offset = usize::from(self.next_fragment) * 8;
            let mut data = [0; 10];
            data[0] = 48;
            data[1] = offset as u8;
            data[2..].copy_from_slice(&ability[offset..offset + 8]);
            self.next_fragment += 1;
            self.last_tx = now;
            return Some(PloamFrame::new(self.id, 0xee, data));
        }
        if self.peer.is_none()
            && now.duration_since(self.started) >= TIMEOUT
            && !self.ability_timeout_reported
        {
            println!(
                "[*] ONU {} private PLOAM EE response incomplete or absent",
                self.id
            );
            self.ability_timeout_reported = true;
            self.fragments = 0;
        }
        if let Some((op, at)) = self.request {
            if now.duration_since(at) < TIMEOUT {
                return None;
            }
            println!("[*] ONU {} private PLOAM F0 op={op} timed out", self.id);
            self.request = None;
        }
        if self.request.is_none() && self.remaining == 0 && now >= self.refresh_at {
            self.remaining = self.peer.unwrap_or(0) & 7;
            self.refresh_at = now + REFRESH;
        }
        if self.request.is_none() && self.remaining != 0 {
            let op = self.remaining.trailing_zeros() as u8;
            self.remaining &= !(1 << op);
            self.sequence = self.sequence.wrapping_add(1);
            self.received = 0;
            self.length = None;
            self.response = [0; 56];
            self.request = Some((op, now));
            self.last_tx = now;
            let mut data = [0; 10];
            data[1] = op;
            data[2] = self.sequence;
            return Some(PloamFrame::new(self.id, 0xf0, data));
        }
        None
    }

    pub fn receive(&mut self, frame: &PloamFrame, now: Instant) {
        if frame.onu_id != self.id {
            return;
        }
        if let Some(fmci) = &mut self.fmci {
            fmci.receive(frame);
        }
        #[cfg(all(feature = "diagnostics", feature = "platform-fiberhome-an4475-g2"))]
        if frame.message_id == 0xf3 {
            if let Some(attempt) = &mut self.recy {
                attempt.receive(now, frame);
            }
            return;
        }
        let data = frame.payload;
        match frame.message_id {
            0xee if self.peer.is_none() && now.duration_since(self.started) < TIMEOUT => {
                let offset = data[1] as usize;
                if data[0] != 48 || offset >= 48 || offset % 8 != 0 {
                    return;
                }
                let bit = 1 << (offset / 8);
                if self.fragments & bit != 0 && self.ability[offset..offset + 8] != data[2..] {
                    self.fragments = 0;
                    return;
                }
                self.ability[offset..offset + 8].copy_from_slice(&data[2..]);
                self.fragments |= bit;
                if self.fragments == 0x3f {
                    if let Some(bits) = parse_ability(&self.ability) {
                        self.peer = Some(bits);
                        self.info.capability_bits = Some(bits);
                        self.remaining = bits & 7;
                        println!(
                            "[+] ONU {} private PLOAM EE capability bits=0x{:02x} (unverified)",
                            self.id, bits
                        );
                    } else {
                        println!(
                            "[-] ONU {} private PLOAM EE invalid capability records",
                            self.id
                        );
                    }
                    self.fragments = 0;
                }
            }
            0xf0 if self.request.is_some() && data[3] == self.sequence => {
                let (op, at) = self.request.unwrap();
                if now.duration_since(at) >= TIMEOUT {
                    return;
                }
                if data[0] != 0 {
                    println!(
                        "[-] ONU {} private PLOAM F0 op={op} status={}",
                        self.id, data[0]
                    );
                    self.request = None;
                    return;
                }
                let len = data[1] as usize;
                let offset = data[2] as usize;
                if len == 0
                    || len > 56
                    || offset >= len
                    || offset % 6 != 0
                    || self.length.is_some_and(|v| v != len)
                {
                    return;
                }
                self.length = Some(len);
                for i in 0..6.min(len - offset) {
                    let pos = offset + i;
                    let bit = 1u64 << pos;
                    if self.received & bit != 0 && self.response[pos] != data[4 + i] {
                        self.request = None;
                        return;
                    }
                    self.response[pos] = data[4 + i];
                    self.received |= bit;
                }
                if self.received == (1u64 << len) - 1 {
                    self.info.samples[usize::from(op)] = Some((self.response[..len].to_vec(), now));
                    println!(
                        "[+] ONU {} private PLOAM F0 op={op} complete: {len} bytes (values uncalibrated)",
                        self.id
                    );
                    self.request = None;
                }
            }
            _ => {}
        }
    }
}

fn parse_ability(data: &[u8; 48]) -> Option<u8> {
    let len = u16::from_le_bytes([data[0], data[1]]) as usize;
    if len > 46 {
        return None;
    }
    let mut offset = 2;
    let end = 2 + len;
    let mut found = None;
    while offset < end {
        if end - offset < 4 {
            return None;
        }
        let size = data[offset + 3] as usize;
        if size < 4 || offset + size > end {
            return None;
        }
        if data[offset] == 0 {
            if size < 12 || found.is_some() {
                return None;
            }
            found = Some(if data[offset + 1] == 1 && data[offset + 2] == 1 {
                data[offset + 4]
            } else {
                0
            });
        }
        offset += size;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rx_power_uses_v152_calibration_and_rejects_invalid_values() {
        let mut data = [0u8; 28];
        data[0] = 1;
        data[4..6].copy_from_slice(&4000u16.to_be_bytes());
        data[18..22].copy_from_slice(&1f32.to_be_bytes());
        assert!((decode_rx_power(&data).unwrap() - 10.0 * 0.4f64.log10()).abs() < 1e-10);
        data[18..22].copy_from_slice(&f32::NAN.to_be_bytes());
        assert_eq!(decode_rx_power(&data), None);
        data[0] = 0;
        assert!(decode_rx_power(&data).is_some());
        data[4..6].fill(0);
        assert_eq!(decode_rx_power(&data), None);
        assert_eq!(decode_rx_power(&data[..27]), None);
    }
    #[test]
    fn out_of_order_fragments_require_full_coverage_and_sequence() {
        let now = Instant::now();
        let mut s = Session::new(2, 1, now);
        let mut ability = [0u8; 48];
        ability[..14].copy_from_slice(&[12, 0, 0, 1, 1, 12, 4, 0, 0, 0, 0, 0, 0, 0]);
        for n in [5, 1, 3, 0, 4] {
            let mut d = [0; 10];
            d[0] = 48;
            d[1] = n * 8;
            d[2..].copy_from_slice(&ability[n as usize * 8..n as usize * 8 + 8]);
            s.receive(&PloamFrame::new(2, 0xee, d), now);
        }
        assert!(s.peer.is_none());
        let mut d = [0; 10];
        d[0] = 48;
        d[1] = 16;
        d[2..].copy_from_slice(&ability[16..24]);
        s.receive(&PloamFrame::new(2, 0xee, d), now);
        assert_eq!(s.peer, Some(4));
        for n in 0..6 {
            assert_eq!(
                s.next(now + Duration::from_millis(n * 50))
                    .unwrap()
                    .message_id,
                0xee
            );
        }
        assert_eq!(
            s.next(now + Duration::from_millis(300)).unwrap().payload[1],
            2
        );
        let mut response = [0; 10];
        response[1] = 2;
        response[3] = 9;
        s.receive(
            &PloamFrame::new(2, 0xf0, response),
            now + Duration::from_millis(301),
        );
        assert!(s.request.is_some());
        response[3] = 1;
        s.receive(
            &PloamFrame::new(2, 0xf0, response),
            now + Duration::from_millis(302),
        );
        assert!(s.request.is_none());
    }
    #[test]
    fn malformed_records_are_rejected() {
        let mut data = [0; 48];
        data[0] = 12;
        data[5] = 0;
        assert_eq!(parse_ability(&data), None);
    }

    #[test]
    fn response_needs_all_fragments_and_send_failure_stops_session() {
        let now = Instant::now();
        let mut s = Session::new(2, 5, now);
        s.next_fragment = 6;
        s.remaining = 4;
        assert!(s.next(now).is_some());
        let mut response = [0; 10];
        response[1] = 8;
        response[2] = 6;
        response[3] = s.sequence;
        s.receive(&PloamFrame::new(2, 0xf0, response), now);
        assert!(s.request.is_some());
        assert!(s.info().snapshot(now).optical_thresholds.is_none());
        response[2] = 0;
        s.receive(&PloamFrame::new(2, 0xf0, response), now);
        assert!(s.request.is_none());
        assert_eq!(
            s.info()
                .snapshot(now + Duration::from_secs(4))
                .optical_thresholds
                .unwrap(),
            fttr_api::ExtendedInfoSample {
                raw_hex: "0000000000000000".into(),
                age_seconds: 4
            }
        );
        s.send_failed();
        s.remaining = 1;
        assert!(s.next(now + TIMEOUT).is_none());
    }

    #[test]
    fn completed_queries_are_refreshed_and_keep_last_sample_on_timeout() {
        let now = Instant::now();
        let mut s = Session::new(2, 1, now);
        s.next_fragment = 6;
        s.peer = Some(1);
        s.remaining = 1;
        assert_eq!(s.next(now).unwrap().payload[1], 0);
        let mut response = [0; 10];
        response[1] = 2;
        response[3] = s.sequence;
        response[4..6].copy_from_slice(&[0xab, 0xcd]);
        s.receive(&PloamFrame::new(2, 0xf0, response), now);
        assert_eq!(s.info().snapshot(now).rx_power.unwrap().raw_hex, "ABCD");
        assert!(s.next(now + REFRESH - Duration::from_secs(1)).is_none());
        assert_eq!(s.next(now + REFRESH).unwrap().payload[1], 0);
        assert!(s.next(now + REFRESH + TIMEOUT).is_none());
        assert_eq!(
            s.info()
                .snapshot(now + REFRESH + TIMEOUT)
                .rx_power
                .unwrap()
                .age_seconds,
            63
        );
    }
}
