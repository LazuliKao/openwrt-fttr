use std::net::Ipv4Addr;

pub(super) const ARP_FRAME_LEN: usize = 42;

pub(super) fn build_request(
    source_mac: [u8; 6],
    source_ip: Ipv4Addr,
    target_ip: Ipv4Addr,
) -> [u8; ARP_FRAME_LEN] {
    let mut frame = [0u8; ARP_FRAME_LEN];
    frame[0..6].fill(0xff);
    frame[6..12].copy_from_slice(&source_mac);
    frame[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    frame[14..16].copy_from_slice(&1u16.to_be_bytes()); // Hardware type: Ethernet
    frame[16..18].copy_from_slice(&0x0800u16.to_be_bytes()); // Protocol: IPv4
    frame[18] = 6;
    frame[19] = 4;
    frame[20..22].copy_from_slice(&1u16.to_be_bytes()); // ARP request
    frame[22..28].copy_from_slice(&source_mac);
    frame[28..32].copy_from_slice(&source_ip.octets());
    frame[38..42].copy_from_slice(&target_ip.octets());
    frame
}

#[derive(Debug, Clone, Copy)]
pub(super) struct HostRange {
    first: u32,
    count: u64,
}

impl HostRange {
    pub(super) fn new(local: Ipv4Addr, prefix: u8) -> Option<Self> {
        let prefix = prefix.min(32);
        if prefix > 30 {
            return None;
        }
        let ip = u32::from(local);
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        let network = ip & mask;
        let broadcast = network | !mask;
        let count = u64::from(broadcast) - u64::from(network) - 1;
        (count > 0).then_some(Self {
            first: network + 1,
            count,
        })
    }

    pub(super) const fn len(&self) -> u64 {
        self.count
    }

    pub(super) fn nth(&self, index: u64) -> Option<Ipv4Addr> {
        (index < self.count).then(|| Ipv4Addr::from((u64::from(self.first) + index) as u32))
    }

    pub(super) fn position(&self, ip: Ipv4Addr) -> Option<u64> {
        let value = u64::from(u32::from(ip));
        let index = value.checked_sub(u64::from(self.first))?;
        (index < self.count).then_some(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_standard_broadcast_arp_request() {
        let mac = [0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE];
        let frame = build_request(
            mac,
            "192.168.22.1".parse().unwrap(),
            "192.168.22.44".parse().unwrap(),
        );
        assert_eq!(&frame[0..6], &[0xff; 6]);
        assert_eq!(&frame[6..12], &mac);
        assert_eq!(&frame[12..14], &[0x08, 0x06]);
        assert_eq!(&frame[14..18], &[0x00, 0x01, 0x08, 0x00]);
        assert_eq!(&frame[18..22], &[0x06, 0x04, 0x00, 0x01]);
        assert_eq!(&frame[22..28], &mac);
        assert_eq!(&frame[28..32], &[192, 168, 22, 1]);
        assert_eq!(&frame[32..38], &[0; 6]);
        assert_eq!(&frame[38..42], &[192, 168, 22, 44]);
    }

    #[test]
    fn computes_usable_host_ranges_and_rejects_point_to_point_prefixes() {
        let range = HostRange::new("192.168.22.1".parse().unwrap(), 24).unwrap();
        assert_eq!(range.len(), 254);
        assert_eq!(range.nth(0), Some("192.168.22.1".parse().unwrap()));
        assert_eq!(range.nth(253), Some("192.168.22.254".parse().unwrap()));
        assert_eq!(range.nth(254), None);
        assert_eq!(range.position("192.168.22.0".parse().unwrap()), None);
        assert_eq!(range.position("192.168.22.1".parse().unwrap()), Some(0));
        assert_eq!(range.position("192.168.22.254".parse().unwrap()), Some(253));
        assert_eq!(range.position("192.168.22.255".parse().unwrap()), None);
        assert_eq!(
            HostRange::new("10.0.0.1".parse().unwrap(), 16)
                .unwrap()
                .len(),
            65_534
        );
        assert!(HostRange::new("10.0.0.1".parse().unwrap(), 31).is_none());
        assert!(HostRange::new("10.0.0.1".parse().unwrap(), 32).is_none());
    }
}
