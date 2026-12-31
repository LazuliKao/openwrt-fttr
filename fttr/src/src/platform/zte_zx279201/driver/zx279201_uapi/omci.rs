// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! `OmciTransport` backed by `/dev/zx279201` (`TPID_OMCI = 0x0701`).
#![allow(dead_code)]

use super::{
    abi::TPID_OMCI,
    rx::{RxDispatcher, RxSubscription},
};
use crate::{
    platform::zte_zx279201::fpp,
    pon_engine::omci::{session::OmciTransport, wire::BaselineFrame},
};
use std::{io, sync::Arc, time::Instant};

pub struct Zx201OmciTransport {
    rx: Arc<RxDispatcher>,
    subscription: RxSubscription,
    omcc_tag: u16,
    deadline: Option<Instant>,
    request: Option<BaselineFrame>,
}

impl Zx201OmciTransport {
    fn open_with_subscription(
        rx: &Arc<RxDispatcher>,
        omcc_tag: u16,
        subscription: RxSubscription,
    ) -> io::Result<Self> {
        let rsmcon = rx.device().reg_read(fpp::REG_RSMCON_0_G_FPP)?;
        if rsmcon & (fpp::RSMCON_OMCI_HW_CRC | fpp::RSMCON_CRC_DISABLE) != fpp::RSMCON_OMCI_HW_CRC {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "ZX201 OMCI hardware CRC and reassembly must be enabled",
            ));
        }
        Ok(Self {
            rx: Arc::clone(rx),
            subscription,
            omcc_tag,
            deadline: None,
            request: None,
        })
    }

    pub fn open(rx: &Arc<RxDispatcher>, omcc_tag: u16) -> io::Result<Self> {
        let subscription = rx.subscribe(TPID_OMCI, omcc_tag)?;
        Self::open_with_subscription(rx, omcc_tag, subscription)
    }

    pub fn open_epoch(rx: &Arc<RxDispatcher>, omcc_tag: u16, epoch: u64) -> io::Result<Self> {
        let subscription = rx.subscribe_epoch(TPID_OMCI, omcc_tag, epoch)?;
        Self::open_with_subscription(rx, omcc_tag, subscription)
    }
}

fn decode_baseline_pdu(pdu: &[u8]) -> io::Result<BaselineFrame> {
    // The FPP envelope carries the actual receive length. Retained CRC bytes
    // must pass software validation; the short form requires the RSM mode
    // checked by open().
    if pdu.len() == fpp::OMCI_HW_CRC_PDU_LEN {
        BaselineFrame::from_hardware_crc_bytes(pdu)
    } else {
        BaselineFrame::from_bytes(pdu)
    }
}

fn decode_wire_frame(omcc_tag: u16, data: &[u8]) -> Option<BaselineFrame> {
    fpp::decode_omci_eth_frame(omcc_tag, data).and_then(|pdu| decode_baseline_pdu(pdu).ok())
}

impl OmciTransport for Zx201OmciTransport {
    fn send(&mut self, frame: &BaselineFrame) -> io::Result<()> {
        if self.request.as_ref().is_none_or(|previous| {
            previous.transaction_id != frame.transaction_id
                || previous.message_type != frame.message_type
        }) {
            let omcc_tag = self.omcc_tag;
            self.subscription.retain_queued(|raw| {
                decode_wire_frame(omcc_tag, raw).is_some_and(|reply| !reply.answers(frame))
            })?;
        }
        let wire = fpp::encode_omci_eth_frame(&frame.to_hardware_crc_bytes());
        self.rx.device().tx_frame(TPID_OMCI, self.omcc_tag, &wire)?;
        self.request = Some(*frame);
        Ok(())
    }

    fn receive(&mut self) -> io::Result<Option<BaselineFrame>> {
        let effective = self.deadline;
        self.receive_with_deadline(effective)
    }

    fn receive_until(&mut self, deadline: Instant) -> io::Result<Option<BaselineFrame>> {
        let effective = Some(self.deadline.map_or(deadline, |outer| outer.min(deadline)));
        self.receive_with_deadline(effective)
    }

    fn waits_internally(&self) -> bool {
        true
    }

    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
}

impl Zx201OmciTransport {
    fn receive_with_deadline(
        &mut self,
        deadline: Option<Instant>,
    ) -> io::Result<Option<BaselineFrame>> {
        let omcc_tag = self.omcc_tag;
        let expected = self.request;
        let data = self.subscription.poll_matching_wait(deadline, |raw| {
            decode_wire_frame(omcc_tag, raw).is_some_and(|frame| {
                expected
                    .as_ref()
                    .is_none_or(|request| frame.answers(request))
            })
        })?;
        Ok(data.and_then(|bytes| decode_wire_frame(omcc_tag, &bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_rx_validates_retained_crc_and_rejects_partial_trailers() {
        let frame = BaselineFrame::new(7, 0x29, 0x100, 0, [0; 32]);
        let mut pdu = frame.to_bytes();
        assert_eq!(decode_baseline_pdu(&pdu).unwrap().transaction_id, 7);
        assert_eq!(decode_baseline_pdu(&pdu[..44]).unwrap().transaction_id, 7);
        assert!(decode_baseline_pdu(&pdu[..47]).is_err());
        pdu[47] ^= 1;
        assert!(decode_baseline_pdu(&pdu).is_err());
    }
}
