// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Single-ONU, directed GEM diagnostic. ONU-side OMCI operations are GET only.
use openwrt_fttr::{
    platform::zte_zx279201::{
        driver::zx279201_uapi::{abi as zx279201, omci::Zx201OmciTransport, rx::RxDispatcher},
        fpp, state,
    },
    pon_engine::omci::{messages::GetResponse, session::OmciSession},
};
use std::{
    fs::File,
    io::{self, Read},
    net::Ipv4Addr,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const ETHERTYPE_ARP: u16 = 0x0806;
const TPID_VLAN: u16 = 0x8100;
const ARP_HEADER: [u8; 6] = [0, 1, 0x08, 0, 6, 4];

pub(super) const USAGE: &str =
    "--gem-arp <sn-file> <gem-ctp-hex> <peer-mac> <probe-ip> <peer-ip> <untagged|vid>";

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn hex_octets<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

#[derive(Clone, Copy)]
struct Arp {
    peer: [u8; 6],
    source_ip: Ipv4Addr,
    peer_ip: Ipv4Addr,
    vid: Option<u16>,
}

impl Arp {
    fn request(self, source: [u8; 6]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(60);
        frame.extend(self.peer);
        frame.extend(source);
        if let Some(vid) = self.vid {
            frame.extend(TPID_VLAN.to_be_bytes());
            frame.extend(vid.to_be_bytes());
        }
        frame.extend(ETHERTYPE_ARP.to_be_bytes());
        frame.extend(ARP_HEADER);
        frame.extend(1u16.to_be_bytes());
        frame.extend(source);
        frame.extend(self.source_ip.octets());
        frame.extend([0; 6]);
        frame.extend(self.peer_ip.octets());
        frame.resize(60, 0); // Without FCS or the driver-inserted GEM tag.
        frame
    }

    fn matches_reply(self, frame: &[u8], gem: u16, source: [u8; 6]) -> bool {
        let Some(eth) = frame.get(..16) else {
            return false;
        };
        if eth[..6] != source
            || eth[6..12] != self.peer
            || eth[12..14] != zx279201::TPID_ETH.to_be_bytes()
            || eth[14..16] != gem.to_be_bytes()
        {
            return false;
        }
        let mut offset = 16;
        if let Some(vid) = self.vid {
            let Some(vlan) = frame.get(offset..offset + 4) else {
                return false;
            };
            if vlan[..2] != TPID_VLAN.to_be_bytes()
                || u16::from_be_bytes([vlan[2], vlan[3]]) & 0x0fff != vid
            {
                return false;
            }
            offset += 4;
        }
        let Some(arp) = frame.get(offset..offset + 30) else {
            return false;
        };
        arp[..2] == ETHERTYPE_ARP.to_be_bytes()
            && arp[2..8] == ARP_HEADER
            && arp[8..10] == 2u16.to_be_bytes()
            && arp[10..16] == self.peer
            && arp[16..20] == self.peer_ip.octets()
            && arp[20..26] == source
            && arp[26..30] == self.source_ip.octets()
    }
}

pub(super) struct Probe {
    sn: [u8; 8],
    ctp: u16,
    arp: Arp,
    source: [u8; 6],
    pub(super) rx: Arc<RxDispatcher>,
}

impl Probe {
    pub(super) fn open(args: &[String]) -> io::Result<Self> {
        let [sn_file, ctp, peer, source_ip, peer_ip, vid] = args else {
            return Err(invalid(USAGE));
        };
        let ctp = u16::from_str_radix(ctp.strip_prefix("0x").unwrap_or(ctp), 16)
            .map_err(|_| invalid("invalid GEM CTP entity ID"))?;
        let peer = if peer.len() == 17 && peer.split(':').all(|octet| octet.len() == 2) {
            hex_octets::<6>(&peer.replace(':', ""))
        } else {
            None
        }
        .filter(|mac| mac[0] & 1 == 0 && *mac != [0; 6])
        .ok_or_else(|| invalid("expected a unicast peer MAC"))?;
        let address = |text: &str| {
            let ip: Ipv4Addr = text.parse().map_err(|_| invalid("invalid IPv4 address"))?;
            if ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || ip.is_loopback() {
                return Err(invalid("expected a usable unicast IPv4 address"));
            }
            Ok(ip)
        };
        let source_ip = address(source_ip)?;
        let peer_ip = address(peer_ip)?;
        if source_ip == peer_ip {
            return Err(invalid("probe and peer IPv4 addresses must differ"));
        }
        let vid = match vid.as_str() {
            "untagged" => None,
            raw => Some(
                raw.parse::<u16>()
                    .ok()
                    .filter(|vid| (1..=4094).contains(vid))
                    .ok_or_else(|| invalid("expected an 802.1Q VID (1–4094) or untagged"))?,
            ),
        };
        let mut text = String::new();
        File::open(sn_file)?.take(64).read_to_string(&mut text)?;
        let sn = hex_octets::<8>(text.trim())
            .filter(|_| text.len() < 64)
            .ok_or_else(|| invalid("SN file must contain exactly 16 hexadecimal digits"))?;

        let mut source = [0; 6];
        File::open("/dev/urandom")?.read_exact(&mut source)?;
        source[0] = (source[0] & !1) | 2;
        if source == peer {
            source[5] ^= 1;
        }
        let rx = RxDispatcher::open()?;
        let dev = rx.device();
        let info = dev.info()?;
        let ready = zx279201::FLAG_TRANSPORT_READY | zx279201::FLAG_DATAPATH_READY;
        if info.version != zx279201::UAPI_VERSION || info.flags & ready != ready {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "ZX201 datapath is not ready or has an incompatible ABI",
            ));
        }
        dev.claim()?;
        let snap = fpp::MacSnapshot::read(dev)?;
        if !snap.dtx_tx_cfg.pondis_soft()
            || snap.dtx_tx_cfg.tx_enabled()
            || snap.dba_cbac & (fpp::DBA_CBAC_CBAE | fpp::DBA_CBAC_SWOVR) != 0
            || dev.info()?.rx_queued != 0
        {
            return Err(io::Error::other(
                "GEM ARP requires an idle, isolated PON and empty RX FIFO",
            ));
        }
        if snap.omci_tpid != u32::from(zx279201::TPID_OMCI)
            || snap.eth_tpid != u32::from(zx279201::TPID_ETH)
        {
            return Err(io::Error::other("unexpected private TPIDs"));
        }
        Ok(Self {
            sn,
            ctp,
            arp: Arp {
                peer,
                source_ip,
                peer_ip,
                vid,
            },
            source,
            rx,
        })
    }

    pub(super) fn targets(&self, vendor: [u8; 4], serial: [u8; 4]) -> bool {
        self.sn[..4] == vendor && self.sn[4..] == serial
    }

    fn verify_binding(&self, omci: &mut OmciSession, gem: u16) -> io::Result<()> {
        omci.finish_before(Instant::now() + Duration::from_secs(2));
        let onu_g = omci.get(256, 0, 0x2000)?;
        if GetResponse::decode(&onu_g, 0x2000)?.data[..8] != self.sn {
            return Err(io::Error::other(
                "ONU-G serial does not match the selected ONU",
            ));
        }
        let ctp = omci.get(268, self.ctp, 0xe000)?;
        let fields = GetResponse::decode(&ctp, 0xe000)?.data;
        let tcont = u16::from_be_bytes([fields[2], fields[3]]);
        if fields[..2] != gem.to_be_bytes() || fields[4] != 3 || tcont == 0xffff {
            return Err(io::Error::other(
                "GEM CTP is not bound to the expected bidirectional service GEM",
            ));
        }
        let tcont = omci.get(262, tcont, 0x8000)?;
        if GetResponse::decode(&tcont, 0x8000)?.data[..2] != gem.to_be_bytes() {
            return Err(io::Error::other(
                "T-CONT Alloc-ID does not match the steady grant",
            ));
        }
        Ok(())
    }

    pub(super) fn exchange(&self, slot: &state::OnuSlot) -> io::Result<()> {
        let gem = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(slot.onu_id);
        let mut omci = OmciSession::new(Zx201OmciTransport::open(&self.rx, slot.omcc_gem)?);
        self.verify_binding(&mut omci, gem)?;

        let service = self.rx.subscribe(zx279201::TPID_ETH, gem)?;
        let start = Instant::now();
        let deadline = start + Duration::from_secs(2);
        self.rx
            .device()
            .tx_frame(zx279201::TPID_ETH, gem, &self.arp.request(self.source))?;
        println!(
            "gem-arp: driver accepted TX onu={} epoch={} gem=0x{gem:04x}",
            slot.onu_id, slot.epoch
        );

        let mut unmatched = 0u32;
        while Instant::now() < deadline {
            if let Some(frame) = service.poll(Some(deadline))? {
                if self.arp.matches_reply(&frame, gem, self.source) {
                    let elapsed = start.elapsed().as_micros();
                    println!(
                        "gem-arp: matched directed reply rtt_us={elapsed} unmatched={unmatched}"
                    );
                    self.verify_binding(&mut omci, gem)?;
                    println!("gem-arp: OMCI binding rechecked after reply");
                    return Ok(());
                }
                unmatched += 1;
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        eprintln!("gem-arp: unmatched service frames={unmatched}");
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "no matching ARP reply; driver acceptance alone is not delivery",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const PEER: [u8; 6] = [2, 0, 0, 0, 0, 2];
    const GEM: u16 = 0x0100;

    #[test]
    fn accepts_only_current_directed_reply_on_selected_gem_and_vlan() {
        for vid in [None, Some(123)] {
            let arp = Arp {
                peer: PEER,
                source_ip: Ipv4Addr::new(192, 0, 2, 1),
                peer_ip: Ipv4Addr::new(192, 0, 2, 2),
                vid,
            };
            let mut reply = vec![2, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 2, 0x07, 0x02, 0x01, 0x00];
            if vid.is_some() {
                // The network can remark PCP without changing the service VID.
                reply.extend([0x81, 0, 0xa0, 123]);
            }
            reply.extend([0x08, 0x06, 0, 1, 8, 0, 6, 4, 0, 2]);
            reply.extend(PEER);
            reply.extend([192, 0, 2, 2]);
            reply.extend(SOURCE);
            reply.extend([192, 0, 2, 1]);
            assert!(arp.matches_reply(&reply, GEM, SOURCE));
            assert!(!arp.matches_reply(&reply, GEM + 1, SOURCE));
            assert!(!arp.matches_reply(&reply, GEM, [2, 0, 0, 0, 0, 3]));
            assert!(!arp.matches_reply(&reply[..reply.len() - 1], GEM, SOURCE));
            assert!(!arp.matches_reply(&reply, GEM, PEER));
            let mut wrong_ip = reply.clone();
            *wrong_ip.last_mut().unwrap() ^= 1;
            assert!(!arp.matches_reply(&wrong_ip, GEM, SOURCE));
            let wrong_vlan = Arp {
                vid: Some(124),
                ..arp
            };
            assert!(!wrong_vlan.matches_reply(&reply, GEM, SOURCE));
            let mut request = arp.request(SOURCE);
            assert_eq!(
                &request[12..14],
                if vid.is_some() { &[0x81, 0] } else { &[8, 6] }
            );
            request.splice(12..12, [0x07, 0x02, 0x01, 0x00]);
            assert!(!arp.matches_reply(&request, GEM, SOURCE));
        }
    }
}
