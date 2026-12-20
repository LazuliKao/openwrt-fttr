//! FTTR edge-ONU OLT-type negotiation over OMCI.
//!
//! Huawei FTTR edge ONUs (K153-class) police the FTTR OLT type through a
//! proprietary managed entity, `Extend Ont3 Ability` (class 65423, 0xFF8F).
//! Until an OLT writes the OLT-type state on that entity, the edge ONU
//! fails its FTTR OLT-type check and enters a "close optic and keep silent
//! 5 min" loop, which surfaces as an almost-periodic ~295 s uplink drop.
//!
//! The sequence an FTTR master applies to an edge ONU at registration, and
//! what this module reproduces, is:
//!
//! 1. `GET` class 65423 instance 0, mask 0x000E - probe the entity.
//! 2. `SET` class 65423 instance 0, mask 0x0002, one attribute byte 0x01.
//! 3. `GET` class 65423 instance 0, mask 0x0014 - read back attr #3 (1 B)
//!    and attr #5 (4 B).
//!
//! The master issues the write right after registration and repeats it
//! once after service-plane provisioning; both rounds are reproduced by the
//! caller.
//!
//! Devices without the entity answer the probe with an OMCI result error
//! (unknown managed entity / instance); that is a clean "not an FTTR edge
//! ONU" outcome, not a failure. Transport errors and any other result are
//! still propagated.
//!
//! Class 65423 is vendor-proprietary and absent from the standard ME
//! registry, so baseline Set/Get encodings are used with a raw class id.

use crate::pon_engine::omci::{error::is_absent, OmciSession};
use std::io;

/// `Extend Ont3 Ability` (65423, 0xFF8F): vendor-specific ME carrying the
/// FTTR OLT-type negotiation state.
pub(crate) const EXTEND_ONT3_ABILITY_CLASS: u16 = 0xFF8F;
/// Attribute mask of the probe read.
pub(crate) const PROBE_MASK: u16 = 0x000E;
/// Attribute mask of the OLT-type write: attribute #2 (1 byte), value 0x01.
pub(crate) const OLT_TYPE_SET_MASK: u16 = 0x0002;
pub(crate) const OLT_TYPE_SET_VALUE: u8 = 0x01;
/// Attribute mask of the read-back: attribute #3 (1 B) + attribute #5 (4 B).
pub(crate) const READBACK_MASK: u16 = 0x0014;
/// result(1) + mask(2) + attr #3(1) + attr #5(4).
const READBACK_LEN: usize = 8;

/// Read-back values of a completed OLT-type negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Applied {
    pub att3: u8,
    pub att5: u32,
}

/// Probe the entity and, when present, run one write + read-back round.
/// Returns `None` when the ONU does not expose class 65423 (nothing written).
pub(crate) fn negotiate(session: &mut OmciSession) -> io::Result<Option<Applied>> {
    match session.get(EXTEND_ONT3_ABILITY_CLASS, 0, PROBE_MASK) {
        Ok(_) => {}
        Err(error) if is_absent(&error) => {
            println!("EDGE_ONT_OLT_TYPE=absent (no Extend Ont3 Ability entity)");
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    apply(session).map(Some)
}

/// One write + read-back round without re-probing.
pub(crate) fn apply(session: &mut OmciSession) -> io::Result<Applied> {
    session.set(
        EXTEND_ONT3_ABILITY_CLASS,
        0,
        OLT_TYPE_SET_MASK,
        &[OLT_TYPE_SET_VALUE],
    )?;
    let frame = session.get(EXTEND_ONT3_ABILITY_CLASS, 0, READBACK_MASK)?;
    let (att3, att5) = parse_readback(&frame.payload)?;
    println!(
        "EDGE_ONT_OLT_TYPE_SET_OK class={EXTEND_ONT3_ABILITY_CLASS} inst=0 mask=0x{OLT_TYPE_SET_MASK:04x} value=0x{OLT_TYPE_SET_VALUE:02x} readback att3=0x{att3:02x} att5=0x{att5:08x}"
    );
    Ok(Applied { att3, att5 })
}

/// Baseline GET response payload: result(1) mask(2) attr#3(1) attr#5(4) ...
fn parse_readback(payload: &[u8]) -> io::Result<(u8, u32)> {
    if payload.len() < READBACK_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "FTTR OLT-type read-back shorter than attribute block",
        ));
    }
    Ok((
        payload[3],
        u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pon_engine::omci::{
        messages::RequestBody,
        session::OmciTransport,
        wire::BaselineFrame,
    };
    use std::collections::VecDeque;

    /// Scripted responder: asserts the exact request sequence and returns
    /// canned OMCI responses.
    struct Scripted {
        steps: VecDeque<(u8, u16, u16, Vec<u8>, u8, Vec<u8>)>,
        pending: Option<BaselineFrame>,
        seen: Vec<(u8, u16, u16, Vec<u8>)>,
    }
    impl OmciTransport for Scripted {
        fn send(&mut self, request: &BaselineFrame) -> io::Result<()> {
            let (action, class, mask, data, result, reply) =
                self.steps.pop_front().expect("unexpected OMCI request");
            assert_eq!((request.message_type, request.class_id), (action, class));
            assert_eq!(request.instance_id, 0);
            let expected_mask = u16::from_be_bytes([request.payload[0], request.payload[1]]);
            assert_eq!(expected_mask, mask);
            if action == 0x48 {
                assert_eq!(&request.payload[2..2 + data.len()], &data[..]);
            }
            self.seen
                .push((action, class, expected_mask, request.payload.to_vec()));
            let mut response = *request;
            response.message_type = action & 0x1f | 0x20;
            response.payload = [0; 32];
            response.payload[0] = result;
            if action == 0x49 {
                response.payload[1..3].copy_from_slice(&mask.to_be_bytes());
                response.payload[3..3 + reply.len()].copy_from_slice(&reply);
            }
            self.pending = Some(response);
            Ok(())
        }
        fn receive(&mut self) -> io::Result<Option<BaselineFrame>> {
            Ok(self.pending.take())
        }
    }

    fn step(
        action: u8,
        class: u16,
        mask: u16,
        data: &[u8],
        result: u8,
        reply: &[u8],
    ) -> (u8, u16, u16, Vec<u8>, u8, Vec<u8>) {
        (action, class, mask, data.to_vec(), result, reply.to_vec())
    }

    #[test]
    fn set_request_matches_wire_format() {
        // Set request body: mask 0x0002 + one attribute byte 0x01.
        let body = RequestBody::Set {
            mask: OLT_TYPE_SET_MASK,
            data: &[OLT_TYPE_SET_VALUE],
        }
        .encode()
        .unwrap();
        assert_eq!(&body[..3], &[0x00, 0x02, 0x01]);
        assert!(body[3..].iter().all(|&b| b == 0));
    }

    #[test]
    fn readback_parses_response_body() {
        // GET response body: result 00, mask echo 00 14,
        // attr #3 = 01, attr #5 = 01 00 00 00.
        let mut payload = vec![0x00u8, 0x00, 0x14, 0x01, 0x01, 0x00, 0x00, 0x00];
        payload.extend_from_slice(&[0u8; 24]);
        assert_eq!(parse_readback(&payload).unwrap(), (0x01, 0x0100_0000));
        assert!(parse_readback(&payload[..7]).is_err());
    }

    #[test]
    fn absent_entity_is_a_clean_no_op() {
        // ONU answers the probe with result 4 (unknown managed entity):
        // nothing must be written.
        let transport = Scripted {
            steps: VecDeque::from([step(0x49, 0xFF8F, PROBE_MASK, &[], 4, &[])]),
            pending: None,
            seen: Vec::new(),
        };
        let mut session = OmciSession::new(transport);
        assert_eq!(negotiate(&mut session).unwrap(), None);
    }

    #[test]
    fn probe_is_not_confused_by_other_result_codes() {
        // Result 9 (unsupported mask) is not "absent": propagate.
        let transport = Scripted {
            steps: VecDeque::from([step(0x49, 0xFF8F, PROBE_MASK, &[], 9, &[])]),
            pending: None,
            seen: Vec::new(),
        };
        let mut session = OmciSession::new(transport);
        assert!(negotiate(&mut session).is_err());
    }

    #[test]
    fn edge_onu_gets_set_then_readback() {
        let transport = Scripted {
            steps: VecDeque::from([
                // probe: attrs 2/3/4 present
                step(0x49, 0xFF8F, PROBE_MASK, &[], 0, &[0x01, 0x01, 0x00]),
                // SET accepted
                step(0x48, 0xFF8F, OLT_TYPE_SET_MASK, &[0x01], 0, &[]),
                // GET read-back
                step(
                    0x49,
                    0xFF8F,
                    READBACK_MASK,
                    &[],
                    0,
                    &[0x01, 0x01, 0x00, 0x00, 0x00],
                ),
            ]),
            pending: None,
            seen: Vec::new(),
        };
        let mut session = OmciSession::new(transport);
        let applied = negotiate(&mut session).unwrap().unwrap();
        assert_eq!(
            applied,
            Applied {
                att3: 0x01,
                att5: 0x0100_0000
            }
        );
    }

    #[test]
    fn second_round_skips_the_probe() {
        let transport = Scripted {
            steps: VecDeque::from([
                // probe
                step(0x49, 0xFF8F, PROBE_MASK, &[], 0, &[0x01, 0x01, 0x00]),
                // round 1: SET + GET
                step(0x48, 0xFF8F, OLT_TYPE_SET_MASK, &[0x01], 0, &[]),
                step(
                    0x49,
                    0xFF8F,
                    READBACK_MASK,
                    &[],
                    0,
                    &[0x01, 0x01, 0x00, 0x00, 0x00],
                ),
                // round 2: SET + GET only
                step(0x48, 0xFF8F, OLT_TYPE_SET_MASK, &[0x01], 0, &[]),
                step(
                    0x49,
                    0xFF8F,
                    READBACK_MASK,
                    &[],
                    0,
                    &[0x01, 0x01, 0x00, 0x00, 0x00],
                ),
            ]),
            pending: None,
            seen: Vec::new(),
        };
        let mut session = OmciSession::new(transport);
        assert!(negotiate(&mut session).unwrap().is_some());
        assert!(apply(&mut session).is_ok());
    }
}
