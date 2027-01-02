// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Board profile table for the ZWRT native peripheral backend.
//!
//! Admits known and generic ZX279201 boards; runtime checks enforce chip ID,
//! lease ownership, SerDes PLL lock, and optical calibration readiness.

use fttr_core::platform::zx279201::Board;
use std::{error::Error, fmt};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ZwrtBoardProfile {
    pub board: Board,
    pub name: &'static str,
    pub verified: bool,
    pub native_kmod: &'static str,
    pub native_service: &'static str,
    pub i2c_dt_node: &'static str,
    pub missing_evidence: Option<&'static str>,
}

const fn zwrt_profile(board: Board, name: &'static str, verified: bool) -> ZwrtBoardProfile {
    ZwrtBoardProfile {
        board,
        name,
        verified,
        native_kmod: "kmod-zte-zx279201",
        native_service: "zte-fttrd",
        i2c_dt_node: fttr_core::platform::zx279201::OPTICS_DT_NODE,
        missing_evidence: None,
    }
}

pub const AV5_PROFILE: ZwrtBoardProfile = zwrt_profile(Board::G7615Av5, "zwrt-av5", true);
pub const G7615V2_PROFILE: ZwrtBoardProfile = zwrt_profile(Board::G7615V2, "zwrt-g7615v2", true);
pub const G7715V5_PROFILE: ZwrtBoardProfile = zwrt_profile(Board::G7715V5, "zwrt-g7715v5", true);
pub const G100P17N3_PROFILE: ZwrtBoardProfile =
    zwrt_profile(Board::G100P17N3, "zwrt-g100p-17n3", true);
pub const GENERIC_PROFILE: ZwrtBoardProfile = zwrt_profile(Board::Generic, "zwrt-generic", false);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ZwrtAdmissionError {
    pub board: Board,
    pub reason: &'static str,
}

impl fmt::Display for ZwrtAdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ZWRT ZX279201 board {} rejected: {}",
            self.board.name(),
            self.reason
        )
    }
}

impl Error for ZwrtAdmissionError {}

pub fn admit(board: Board) -> Result<&'static ZwrtBoardProfile, ZwrtAdmissionError> {
    Ok(match board {
        Board::G7615Av5 => &AV5_PROFILE,
        Board::G7615V2 => &G7615V2_PROFILE,
        Board::G7715V5 => &G7715V5_PROFILE,
        Board::G100P17N3 => &G100P17N3_PROFILE,
        Board::Generic => &GENERIC_PROFILE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_all_four_core_models_and_generic_zx279201() {
        for (board, expected) in [
            (Board::G7615Av5, &AV5_PROFILE),
            (Board::G7615V2, &G7615V2_PROFILE),
            (Board::G7715V5, &G7715V5_PROFILE),
            (Board::G100P17N3, &G100P17N3_PROFILE),
            (Board::Generic, &GENERIC_PROFILE),
        ] {
            let profile = admit(board).unwrap();
            assert_eq!(profile, expected);
            assert_eq!(profile.native_kmod, "kmod-zte-zx279201");
            assert_eq!(profile.native_service, "zte-fttrd");
        }
    }
}
