// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Pure UX3326S optical calibration transform. No hardware transactions.

use super::FactoryFormat;
use std::io;

#[derive(PartialEq, Eq)]
pub(super) struct RegisterWrite {
    pub page: u8,
    pub register: u8,
    pub value: u8,
    pub verify_mask: u8,
}

// Page selector, byte offset in the calibration record, word count, and bit width.
const LUTS: [(u8, usize, usize, u8); 5] = [
    (0x81, 0x0a00, 84, 10),
    (0x82, 0x0b00, 84, 10),
    (0x83, 0x0d00, 42, 10),
    (0x84, 0x0c00, 42, 10),
    (0x85, 0x0f00, 42, 6),
];

/// `(page, first register, length)` in factory loader order.
pub const UX3326S_READBACK_RANGES: [(u8, u8, usize); 7] = {
    let mut ranges = [(0, 0, 0); 7];
    let mut i = 0;
    while i < LUTS.len() {
        let (page, _, words, width) = LUTS[i];
        ranges[i] = (page, 0x80, (words * width as usize).div_ceil(8));
        i += 1;
    }
    ranges[5] = (0x80, 0x80, 0x2c);
    ranges[6] = (0x80, 0, 0x6c);
    ranges
};

/// One group per page selection in original loader order. Reset, unlock,
/// signature checking and the final latch are separate hardware operations.
pub(super) fn build_register_plan(record: &[u8]) -> io::Result<Vec<Vec<RegisterWrite>>> {
    let table = FactoryFormat::Ux3326s.inspect_record(0, record);
    if !table.valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            table
                .error
                .unwrap_or_else(|| "invalid UX3326S calibration".into()),
        ));
    }

    let mut plan = Vec::with_capacity(7);
    for (page, offset, words, width) in LUTS {
        let (packed, tail_mask) = pack_words(&record[offset..offset + words * 2], width);
        plan.push(page_writes(page, 0x80, &packed, tail_mask));
    }
    // The lower registers are unpaged; keep selector 0x80 for this group.
    for ((page, base, len), offset) in UX3326S_READBACK_RANGES[5..]
        .iter()
        .copied()
        .zip([0x200, 0x100])
    {
        plan.push(page_writes(page, base, &record[offset..offset + len], 0xff));
    }
    Ok(plan)
}

fn pack_words(src: &[u8], width: u8) -> (Vec<u8>, u8) {
    let mask = (1u32 << width) - 1;
    let mut packed = Vec::new();
    let mut acc = 0u32;
    let mut pending = 0;
    for word in src.chunks_exact(2) {
        let word = u16::from_be_bytes([word[0], word[1]]);
        acc = (acc << width) | (u32::from(word) & mask);
        pending += width;
        while pending >= 8 {
            pending -= 8;
            packed.push((acc >> pending) as u8);
        }
    }
    if pending != 0 {
        packed.push((acc << (8 - pending)) as u8);
    }
    let tail_mask = if pending == 0 {
        0xff
    } else {
        0xff << (8 - pending)
    };
    (packed, tail_mask)
}

fn page_writes(page: u8, base: u8, data: &[u8], tail_mask: u8) -> Vec<RegisterWrite> {
    data.iter()
        .enumerate()
        .map(|(i, &value)| RegisterWrite {
            page,
            register: base + i as u8,
            value,
            verify_mask: if i + 1 == data.len() { tail_mask } else { 0xff },
        })
        .collect()
}

pub(super) fn verify_readback(plan: &[Vec<RegisterWrite>], bytes: &[u8]) -> io::Result<()> {
    let count: usize = plan.iter().map(Vec::len).sum();
    if bytes.len() != count {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected exactly {count} pre-latch readback bytes"),
        ));
    }
    if let Some((reg, _)) = plan
        .iter()
        .flatten()
        .zip(bytes)
        .find(|(reg, actual)| (reg.value ^ **actual) & reg.verify_mask != 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "readback differs at page {:#04x}, register {:#04x}",
                reg.page, reg.register
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zte_calibration::ieee_crc32;

    #[test]
    fn msb_first_packing_vectors() {
        assert_eq!(
            pack_words(&[0x03, 0xff, 0, 0, 0x02, 0xaa, 0x01, 0x55], 10),
            (vec![0xff, 0xc0, 0x0a, 0xa9, 0x55], 0xff)
        );
        assert_eq!(pack_words(&[0, 0x3f, 0, 1], 6), (vec![0xfc, 0x10], 0xf0));
    }

    #[test]
    fn plans_distinct_pages_and_never_includes_latch_transaction() {
        let mut bytes = vec![0; 5740];
        bytes[0xd01] = 1;
        bytes[0xc01] = 2;
        bytes.extend_from_slice(&ieee_crc32(&bytes).to_le_bytes());
        let groups = build_register_plan(&bytes).unwrap();
        let shape: Vec<_> = groups
            .iter()
            .map(|g| {
                (
                    g[0].page,
                    g[0].register,
                    g.len(),
                    g.last().unwrap().verify_mask,
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                (0x81, 0x80, 105, 0xff),
                (0x82, 0x80, 105, 0xff),
                (0x83, 0x80, 53, 0xf0),
                (0x84, 0x80, 53, 0xf0),
                (0x85, 0x80, 32, 0xf0),
                (0x80, 0x80, 44, 0xff),
                (0x80, 0, 108, 0xff)
            ]
        );
        assert_eq!((groups[2][1].value, groups[3][1].value), (0x40, 0x80));
        bytes[0x16] ^= 1;
        assert!(build_register_plan(&bytes).is_err());
    }

    #[test]
    fn readback_ignores_only_lut_padding_and_localizes_a_mismatch() {
        let mut record = vec![0; 5740];
        record.extend_from_slice(&ieee_crc32(&record).to_le_bytes());
        let plan = build_register_plan(&record).unwrap();
        let mut capture = vec![0; 500];
        assert!(verify_readback(&plan, &capture[..499]).is_err());
        capture.push(0);
        assert!(verify_readback(&plan, &capture).is_err());
        capture.pop();
        capture[262] = 0x0f;
        verify_readback(&plan, &capture).unwrap();
        capture[262] = 0x10;
        assert_eq!(
            verify_readback(&plan, &capture).unwrap_err().to_string(),
            "readback differs at page 0x83, register 0xb4"
        );
    }
}
