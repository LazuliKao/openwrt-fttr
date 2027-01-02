// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Supported ZX279201 chip revisions and GPON link profiles.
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

/// Chip revision decoded from `REG_CHIP_ID >> 16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChipRevision {
    Rev0,
    Rev8221,
    StandardFfff,
}

impl ChipRevision {
    pub(super) const fn from_chip_id(chip_id: u32) -> Self {
        match chip_id >> 16 {
            0 => Self::Rev0,
            0x201d => Self::Rev8221,
            _ => Self::StandardFfff,
        }
    }

    pub(super) const fn is_8221_family(self) -> bool {
        matches!(self, Self::Rev0 | Self::Rev8221)
    }

    pub(super) const fn gpon_rxcfg_bits(self) -> u32 {
        match self {
            Self::Rev0 => fpp::URX_RXCFG_GPON_REV0,
            Self::Rev8221 | Self::StandardFfff => fpp::URX_RXCFG_GPON_NONZERO,
        }
    }
}

#[derive(Debug)]
pub(super) struct LinkProfile {
    pub(super) mode: PonMode,
    pub(super) name: &'static str,
    pub(super) revision: ChipRevision,
    pub(super) serdes: Serdes,
    pub(super) t3: (u8, u8),
    pub(super) upstream_overhead: [u8; 10],
}

const GPON_STANDARD_FFFF: LinkProfile = LinkProfile {
    mode: PonMode::Gpon,
    name: "gpon-standard-ffff",
    revision: ChipRevision::StandardFfff,
    serdes: Serdes::FfffNative,
    t3: (
        fpp::GPON_EXT_BURST_PRE_RANGING,
        fpp::GPON_EXT_BURST_POST_RANGING,
    ),
    upstream_overhead: fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD,
};

const GPON_REV8221: LinkProfile = LinkProfile {
    mode: PonMode::Gpon,
    name: "gpon-rev8221",
    revision: ChipRevision::Rev8221,
    serdes: Serdes::Rev8221Native,
    t3: (
        fpp::GPON_EXT_BURST_PRE_RANGING,
        fpp::GPON_EXT_BURST_POST_RANGING,
    ),
    upstream_overhead: fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD,
};

const GPON_REV0: LinkProfile = LinkProfile {
    mode: PonMode::Gpon,
    name: "gpon-rev0",
    revision: ChipRevision::Rev0,
    serdes: Serdes::Rev8221Native,
    t3: (
        fpp::GPON_EXT_BURST_PRE_RANGING,
        fpp::GPON_EXT_BURST_POST_RANGING,
    ),
    upstream_overhead: fpp::GPON_UPSTREAM_OVERHEAD_PAYLOAD,
};

pub(super) fn resolve(
    board: Board,
    chip_id: u32,
    mode: PonMode,
) -> io::Result<&'static LinkProfile> {
    if mode != PonMode::Gpon {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{}: no {mode:?} profile for ZX279201 chip ID {chip_id:#010x}",
                board.name()
            ),
        ));
    }
    Ok(match ChipRevision::from_chip_id(chip_id) {
        ChipRevision::Rev0 => &GPON_REV0,
        ChipRevision::Rev8221 => &GPON_REV8221,
        ChipRevision::StandardFfff => &GPON_STANDARD_FFFF,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_known_and_generic_boards_by_chip_revision() {
        for board in [
            Board::G7615Av5,
            Board::G7615V2,
            Board::G7715V5,
            Board::G100P17N3,
            Board::Generic,
        ] {
            for (rev, expected_rev, expected_serdes) in [
                (0u32, ChipRevision::Rev0, Serdes::Rev8221Native),
                (0x201d, ChipRevision::Rev8221, Serdes::Rev8221Native),
                (0xffff, ChipRevision::StandardFfff, Serdes::FfffNative),
                (0x1234, ChipRevision::StandardFfff, Serdes::FfffNative),
            ] {
                let chip_id = (rev << 16) | 0x0001;
                assert!(resolve(board, chip_id, PonMode::Gpons).is_err());
                let profile = resolve(board, chip_id, PonMode::Gpon).unwrap();
                assert_eq!(profile.revision, expected_rev);
                assert_eq!(profile.serdes, expected_serdes);
                assert_eq!(profile.t3, (0x77, 0x11));
            }
        }
    }
}
