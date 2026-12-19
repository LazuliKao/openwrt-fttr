//! Minimal observed K155 address exchange and notification framing,
//! independent of TLS transport and XML RPC codecs.
//! The caller must authenticate and associate the peer before using this codec.

#[cfg(test)]
use super::framing::Address;
use super::{
    crc32,
    framing::{Frame, Header, Kind},
    hg_discovery_response,
    rpc::{word, RPC_HEADER_LEN},
    DISCOVERY_REQUEST,
};
use std::{io, net::Ipv4Addr};

#[cfg(any(test, feature = "smartlink-diagnostics"))]
pub use super::diagnostics::*;
pub use super::rpc::*;
pub use super::transaction::*;
pub use super::xml::{SimpleXmlResponse, XmlFieldEntry};

const GET_HG_ADDRESS: u32 = 0x10003;
pub const HEARTBEAT_NOTIFY: u32 = 0x10002;
const NOTIFY_ADDRESS_INFO: u32 = 0x10008;
const ADDRESS_LEN: usize = 148;

/// Unicast MAC and descriptor device ID extracted from an observed `0x10008`
/// notification; omits `Debug` so identifiers are not printed into logs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NotifyIdentity {
    pub mac: [u8; 6],
    pub descriptor_device_id: u32,
    pub header_device_id: u32,
}

impl NotifyIdentity {
    pub fn crc_matches_mac(&self) -> bool {
        crc32(&self.mac) == self.descriptor_device_id
    }

    pub fn header_matches_descriptor(&self) -> bool {
        self.header_device_id == self.descriptor_device_id
    }
}

/// Extract the AP MAC and device ID from a valid `0x10008` address notification.
pub fn parse_address_notify(frame: &Frame) -> Option<NotifyIdentity> {
    if !matches!(frame.header.kind, Kind::Notify)
        || frame.header.format != 0
        || frame.payload.len() != 20 + ADDRESS_LEN
        || word(&frame.payload, 8) != NOTIFY_ADDRESS_INFO
        || word(&frame.payload, 16) as usize != ADDRESS_LEN
    {
        return None;
    }
    let desc = &frame.payload[20..];
    let mut mac = [0; 6];
    mac.copy_from_slice(&desc[136..142]);
    if !crate::net_util::is_unicast_mac(mac) {
        return None;
    }
    Some(NotifyIdentity {
        mac,
        descriptor_device_id: word(desc, 128),
        header_device_id: frame.header.source.device,
    })
}

/// One bounded session: only the observed, empty HG-address request is answered.
pub struct AddressSession {
    descriptor: [u8; ADDRESS_LEN],
    answered: bool,
}

pub enum Event {
    Notification { message_id: u32, length: usize },
    AddressResponse(Frame),
    Response(Frame),
    Unsupported,
}

impl AddressSession {
    pub fn new(address: Ipv4Addr, mac: [u8; 6]) -> io::Result<Self> {
        let discovery = hg_discovery_response(&DISCOVERY_REQUEST, address, mac, 1)?;
        Ok(Self {
            descriptor: discovery[16..164].try_into().unwrap(),
            answered: false,
        })
    }

    pub fn handle(&mut self, frame: Frame) -> Event {
        if matches!(frame.header.kind, Kind::Notify) {
            // XML conversion keeps a packed-data length in the notification
            // header; it does not necessarily equal the XML wire length.
            if frame.payload.len() < 20
                || frame.header.format > 1
                || (frame.header.format == 0
                    && word(&frame.payload, 16) as usize != frame.payload.len() - 20)
            {
                return Event::Unsupported;
            }
            return Event::Notification {
                message_id: word(&frame.payload, 8),
                length: frame.payload.len(),
            };
        }
        if matches!(frame.header.kind, Kind::Response) {
            return Event::Response(frame);
        }
        if self.answered
            || !matches!(frame.header.kind, Kind::Request)
            || frame.header.format != 0
            || frame.payload.len() != RPC_HEADER_LEN
            || word(&frame.payload, 12) != GET_HG_ADDRESS
            || word(&frame.payload, 20) != 0
            || word(&frame.payload, 24) < ADDRESS_LEN as u32
        {
            return Event::Unsupported;
        }
        let mut payload = vec![0; RPC_HEADER_LEN + ADDRESS_LEN];
        payload[12..16].copy_from_slice(&GET_HG_ADDRESS.to_le_bytes());
        payload[24..28].copy_from_slice(&(ADDRESS_LEN as u32).to_le_bytes());
        payload[RPC_HEADER_LEN..].copy_from_slice(&self.descriptor);
        self.answered = true;
        Event::AddressResponse(Frame {
            header: Header {
                format: frame.header.format,
                sequence: frame.header.sequence,
                source: frame.header.destination,
                destination: frame.header.source,
                kind: Kind::Response,
            },
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(capacity: u32) -> Frame {
        let mut payload = vec![0; RPC_HEADER_LEN];
        payload[12..16].copy_from_slice(&GET_HG_ADDRESS.to_le_bytes());
        payload[24..28].copy_from_slice(&capacity.to_le_bytes());
        Frame {
            header: Header {
                format: 0,
                sequence: 42,
                source: Address {
                    device: 2,
                    service: 3,
                },
                destination: Address {
                    device: 1,
                    service: 4,
                },
                kind: Kind::Request,
            },
            payload,
        }
    }

    #[test]
    fn replies_once_only_to_valid_address_request() {
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        let mac = [2, 0, 0, 0, 0, 1];
        let mut session = AddressSession::new(ip, mac).unwrap();
        assert!(matches!(session.handle(request(147)), Event::Unsupported));
        let Event::AddressResponse(response) = session.handle(request(148)) else {
            panic!("missing response")
        };
        assert!(matches!(response.header.kind, Kind::Response));
        assert_eq!(response.header.sequence, 42);
        assert_eq!(response.header.source.device, 1);
        assert_eq!(response.header.destination.device, 2);
        assert_eq!(word(&response.payload, 12), GET_HG_ADDRESS);
        assert_eq!(word(&response.payload, 24), 148);
        let expected = hg_discovery_response(&DISCOVERY_REQUEST, ip, mac, 1).unwrap();
        assert_eq!(&response.payload[28..], &expected[16..164]);
        assert!(matches!(session.handle(request(148)), Event::Unsupported));
    }

    #[test]
    fn notification_header_identifies_message_and_checks_body_size() {
        let mut session =
            AddressSession::new(Ipv4Addr::new(192, 0, 2, 1), [2, 0, 0, 0, 0, 1]).unwrap();
        let mut frame = request(148);
        frame.header.kind = Kind::Notify;
        frame.payload = vec![0; 52];
        frame.payload[8..12].copy_from_slice(&0x10002u32.to_le_bytes());
        frame.payload[16..20].copy_from_slice(&32u32.to_le_bytes());
        assert!(matches!(
            session.handle(frame),
            Event::Notification {
                message_id: 0x10002,
                length: 52
            }
        ));
        let mut invalid = request(148);
        invalid.header.kind = Kind::Notify;
        assert!(matches!(session.handle(invalid), Event::Unsupported));
        let mut xml = request(148);
        xml.header.kind = Kind::Notify;
        xml.header.format = 1;
        xml.payload[8..12].copy_from_slice(&0x10013u32.to_le_bytes());
        xml.payload[16..20].copy_from_slice(&152u32.to_le_bytes());
        assert!(matches!(
            session.handle(xml),
            Event::Notification {
                message_id: 0x10013,
                ..
            }
        ));
    }

    #[test]
    fn address_notify_validates_mac_and_crc32_device_id() {
        let ip = Ipv4Addr::new(192, 0, 2, 10);
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let desc = hg_discovery_response(&DISCOVERY_REQUEST, ip, mac, 1).unwrap();
        let expected_id = crc32(&mac);
        let mut payload = vec![0; 20 + ADDRESS_LEN];
        payload[8..12].copy_from_slice(&NOTIFY_ADDRESS_INFO.to_le_bytes());
        payload[16..20].copy_from_slice(&(ADDRESS_LEN as u32).to_le_bytes());
        payload[20..].copy_from_slice(&desc[16..164]);
        let mut frame = Frame {
            header: Header {
                format: 0,
                sequence: 1,
                source: Address {
                    device: expected_id,
                    service: 1,
                },
                destination: Address {
                    device: 0,
                    service: 1,
                },
                kind: Kind::Notify,
            },
            payload,
        };
        let parsed = parse_address_notify(&frame).expect("valid 0x10008");
        assert_eq!(parsed.mac, mac);
        assert!(parsed.crc_matches_mac());
        assert!(parsed.header_matches_descriptor());

        frame.header.source.device ^= 1;
        let mismatched_hdr = parse_address_notify(&frame).expect("still parses");
        assert!(!mismatched_hdr.header_matches_descriptor());

        frame.payload[20 + 136] = 0x03; // multicast MAC rejected
        assert!(parse_address_notify(&frame).is_none());
    }
}
