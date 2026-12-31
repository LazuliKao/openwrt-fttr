// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! 108-byte mini-olt CPU frame encoding for ZWRT baseline OMCI.
//!
//! Layout (all multi-byte fields big-endian):
//! - `0..6`:   fixed OMCI destination address `02:00:5a:54:45:01`
//! - `6..12`:  host mini-olt MAC
//! - `12..14`: private TPID `0x0701`
//! - `14..16`: OMCC GEM port (ONU-ID)
//! - `16..18`: EtherType `0x88b5`
//! - `18..64`: 46 bytes zero padding
//! - `64..108`: 44-byte baseline OMCI PDU with hardware-checked trailer/CRC

use crate::pon_engine::omci::wire::BaselineFrame;
use std::io;

pub(crate) const FRAME_LEN: usize = 108;
pub(crate) const CPU_HEADER_LEN: usize = 64;

pub(crate) const OMCI_DA: [u8; 6] = [0x02, 0x00, 0x5a, 0x54, 0x45, 0x01];
pub(crate) const DEFAULT_HOST_MAC: [u8; 6] = [0x02, 0x00, 0x5a, 0x54, 0x45, 0x00];
pub(crate) const OMCI_TPID: u16 = 0x0701;
pub(crate) const OMCI_ETHER_TYPE: u16 = 0x88b5;

pub(crate) fn encode_frame(host_mac: [u8; 6], gem: u16, frame: &BaselineFrame) -> [u8; FRAME_LEN] {
    let mut bytes = [0u8; FRAME_LEN];
    bytes[0..6].copy_from_slice(&OMCI_DA);
    bytes[6..12].copy_from_slice(&host_mac);
    bytes[12..14].copy_from_slice(&OMCI_TPID.to_be_bytes());
    bytes[14..16].copy_from_slice(&gem.to_be_bytes());
    bytes[16..18].copy_from_slice(&OMCI_ETHER_TYPE.to_be_bytes());
    // 18..64 stays zero as the 46-byte CPU header pad.
    bytes[CPU_HEADER_LEN..].copy_from_slice(&frame.to_hardware_crc_bytes());
    bytes
}

/// Parse a received mini-olt frame into `(gem, baseline response)`.
///
/// The chip fills DA, SA and the type field itself (`omci_olt.c` ignores them
/// on RX), so only the OMCI TPID, GEM port and hardware CRC PDU are validated.
/// Truncated frames, non-OMCI TPIDs, requests/autonomous messages, unsupported
/// device IDs and bad trailers fail closed.
pub(crate) fn parse_response_frame(bytes: &[u8]) -> io::Result<(u16, BaselineFrame)> {
    if bytes.len() < FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "ZWRT mini-olt frame truncated: {} < {FRAME_LEN}",
                bytes.len()
            ),
        ));
    }
    let tpid = u16::from_be_bytes([bytes[12], bytes[13]]);
    if tpid != OMCI_TPID {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("ZWRT mini-olt frame has unexpected TPID {tpid:#06x}"),
        ));
    }
    let gem = u16::from_be_bytes([bytes[14], bytes[15]]);
    let pdu = &bytes[CPU_HEADER_LEN..FRAME_LEN];
    let message_type = pdu[2];
    if message_type & 0x60 != 0x20 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "ZWRT mini-olt frame is not an OMCI baseline response (msg_type={message_type:#04x})"
            ),
        ));
    }
    let frame = BaselineFrame::from_hardware_crc_bytes(pdu)?;
    Ok((gem, frame))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response() -> BaselineFrame {
        BaselineFrame::new(0x8001, 0x29, 0x00ff, 0x0000, [0x5a; 32])
    }

    #[test]
    fn frame_layout_matches_mini_olt_cpu_header_and_round_trips() {
        let frame = response();
        let wire = encode_frame(DEFAULT_HOST_MAC, 0x0102, &frame);
        assert_eq!(wire.len(), 108);
        assert_eq!(&wire[0..6], &OMCI_DA);
        assert_eq!(&wire[6..12], &DEFAULT_HOST_MAC);
        assert_eq!(u16::from_be_bytes([wire[12], wire[13]]), 0x0701);
        assert_eq!(u16::from_be_bytes([wire[14], wire[15]]), 0x0102);
        assert_eq!(u16::from_be_bytes([wire[16], wire[17]]), 0x88b5);
        assert!(wire[18..64].iter().all(|byte| *byte == 0));
        assert_eq!(&wire[64..108], &frame.to_hardware_crc_bytes());

        let (gem, decoded) = parse_response_frame(&wire).unwrap();
        assert_eq!(gem, 0x0102);
        assert_eq!(decoded.transaction_id, frame.transaction_id);
        assert_eq!(decoded.message_type, frame.message_type);
        assert_eq!(decoded.class_id, frame.class_id);
        assert_eq!(decoded.instance_id, frame.instance_id);
        assert_eq!(decoded.payload, frame.payload);
    }

    #[test]
    fn request_frames_and_bad_frames_are_rejected() {
        let mut frame = response();
        frame.message_type = 0x49; // baseline SET request, not a response
        let wire = encode_frame(DEFAULT_HOST_MAC, 0x0102, &frame);
        assert_eq!(
            parse_response_frame(&wire).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let good = encode_frame(DEFAULT_HOST_MAC, 0x0102, &response());
        assert_eq!(
            parse_response_frame(&good[..107]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );

        let mut bad_tpid = good;
        bad_tpid[13] = 0x02;
        assert_eq!(
            parse_response_frame(&bad_tpid).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // The chip rewrites DA/SA/type on RX; the parser must not require the
        // TX-side EtherType at bytes 16..18.
        let mut hardware_type = good;
        hardware_type[16..18].copy_from_slice(&[0x08, 0x00]);
        assert!(parse_response_frame(&hardware_type).is_ok());

        let mut bad_trailer = good;
        bad_trailer[64 + 43] = 0x24;
        assert_eq!(
            parse_response_frame(&bad_trailer).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut bad_dev = good;
        bad_dev[64 + 3] = 0x0b;
        assert_eq!(
            parse_response_frame(&bad_dev).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
