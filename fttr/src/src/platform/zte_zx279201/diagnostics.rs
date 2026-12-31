// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Read-only hardware diagnostics for the ZTE ZX279201 downlink mini-OLT.
use crate::platform::backend::PlatformDiagnostics;
use fttr_core::{diagnostics::RegisterSpace, zte_offline::ZteOffline};
use std::{io, path::Path};

pub(crate) struct Zx279201Diagnostics;

impl PlatformDiagnostics for Zx279201Diagnostics {
    fn validate_register_access(
        &self,
        space: RegisterSpace,
        address: u32,
        row: u32,
        words: usize,
    ) -> io::Result<()> {
        ZteOffline.validate_register_access(space, address, row, words)
    }

    fn open_registers(
        &self,
        endpoint: &Path,
    ) -> io::Result<Box<dyn fttr_core::diagnostics::RegisterSession>> {
        ZteOffline.open_registers(endpoint)
    }

    fn read_fpga_reg(&self, address: u32) -> io::Result<u32> {
        ZteOffline.read_fpga_reg(address)
    }

    fn read_bosa_reg(&self, address: u32) -> io::Result<u32> {
        ZteOffline.read_bosa_reg(address)
    }

    fn firmware_status(&self) -> String {
        ZteOffline.firmware_status()
    }
}
