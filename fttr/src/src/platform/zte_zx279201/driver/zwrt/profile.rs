// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Board admission table for the ZWRT native peripheral backend.
//!
//! G7615AV5 is the only board with a validated ZWRT DTS/ABI baseline at P2.
//! G7615V2/G7715V5 must fail closed before any device access until their own
//! image and bench evidence are recorded.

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

pub const AV5_PROFILE: ZwrtBoardProfile = ZwrtBoardProfile {
    board: Board::G7615Av5,
    name: "zwrt-av5",
    verified: true,
    native_kmod: "kmod-zte-zx279201",
    native_service: "zte-fttrd",
    i2c_dt_node: fttr_core::platform::zx279201::OPTICS_DT_NODE,
    missing_evidence: None,
};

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
    match board {
        Board::G7615Av5 => Ok(&AV5_PROFILE),
        Board::G7615V2 => Err(ZwrtAdmissionError {
            board,
            reason: "missing validated ZWRT G7615V2 image/DTS and bench evidence",
        }),
        Board::G7715V5 => Err(ZwrtAdmissionError {
            board,
            reason: "missing validated ZWRT G7715V5 image/DTS and bench evidence",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_g7615av5_is_admitted_for_zwrt_p2() {
        let profile = admit(Board::G7615Av5).unwrap();
        assert_eq!(profile, &AV5_PROFILE);
        assert_eq!(profile.native_kmod, "kmod-zte-zx279201");
        assert_eq!(profile.native_service, "zte-fttrd");
        assert!(profile.verified);
    }

    #[test]
    fn g7615v2_and_g7715v5_fail_closed_without_side_effects() {
        for board in [Board::G7615V2, Board::G7715V5] {
            let error = admit(board).unwrap_err();
            assert_eq!(error.board, board);
            assert!(error.reason.contains("missing validated"));
        }
    }
}
