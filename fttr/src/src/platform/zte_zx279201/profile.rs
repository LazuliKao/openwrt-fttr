// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Supported board/chip/mode combinations, independent of hardware I/O.
#![allow(dead_code)]

use super::fpp;
use fttr_core::platform::zx279201::Board;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PonMode {
    Gpon,
    // Reserved until a complete physical and protocol profile is verified.
    #[allow(dead_code)]
    Gpons,
}

impl PonMode {
    pub(super) const fn rates(self) -> (f32, f32) {
        match self {
            Self::Gpon => (2.488, 1.244),
            Self::Gpons => (2.488, 2.488),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Serdes {
    Rev8221Native,
    FfffNative,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rx {
    Av5_8221,
    Av5Ffff,
    StandardFfff,
}

#[derive(Debug)]
pub(super) struct LinkProfile {
    pub(super) mode: PonMode,
    pub(super) name: &'static str,
    pub(super) serdes: Serdes,
    pub(super) rx: Rx,
    pub(super) t3: (u8, u8),
    pub(super) upstream_overhead: [u8; 10],
}

const AV5_8221: LinkProfile = LinkProfile {
    mode: PonMode::Gpon,
    name: "gpon-av5-8221",
    serdes: Serdes::Rev8221Native,
    rx: Rx::Av5_8221,
    t3: (0x77, 0x20),
    upstream_overhead: fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD,
};
const AV5_FFFF: LinkProfile = LinkProfile {
    mode: PonMode::Gpon,
    name: "gpon-av5-ffff",
    serdes: Serdes::FfffNative,
    rx: Rx::Av5Ffff,
    t3: (0x77, 0x20),
    upstream_overhead: fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD,
};
const STANDARD_FFFF: LinkProfile = LinkProfile {
    mode: PonMode::Gpon,
    name: "gpon-standard-ffff",
    serdes: Serdes::FfffNative,
    rx: Rx::StandardFfff,
    // Standard GPON T3 preamble length; V2 still needs independent SerDes validation.
    t3: (0x77, 0x11),
    upstream_overhead: fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD,
};

pub(super) fn resolve(
    board: Board,
    chip_id: u32,
    mode: PonMode,
) -> io::Result<&'static LinkProfile> {
    match (board, chip_id >> 16, mode) {
        (Board::G7615Av5, 0 | 0x201d, PonMode::Gpon) => Ok(&AV5_8221),
        (Board::G7615Av5, 0xffff, PonMode::Gpon) => Ok(&AV5_FFFF),
        (Board::G7615V2 | Board::G7715V5, 0xffff, PonMode::Gpon) => Ok(&STANDARD_FFFF),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{}: no {mode:?} profile for ZX279201 chip ID {chip_id:#010x}",
                board.name()
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unverified_mode_and_revision_combinations() {
        for board in [Board::G7615Av5, Board::G7615V2, Board::G7715V5] {
            for rev in [0, 0x201d, 0xffff, 0x8221] {
                let chip_id = (rev << 16) | 0x1234;
                assert!(resolve(board, chip_id, PonMode::Gpons).is_err());
                let expected = match (board, rev) {
                    (Board::G7615Av5, 0 | 0x201d) => Some((Serdes::Rev8221Native, Rx::Av5_8221)),
                    (Board::G7615Av5, 0xffff) => Some((Serdes::FfffNative, Rx::Av5Ffff)),
                    (_, 0xffff) => Some((Serdes::FfffNative, Rx::StandardFfff)),
                    _ => None,
                };
                assert_eq!(
                    resolve(board, chip_id, PonMode::Gpon)
                        .ok()
                        .map(|p| (p.serdes, p.rx)),
                    expected
                );
            }
        }
    }
}
