// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Thin re-export of the shared `/dev/zx279201` ioctl wrapper in `fttr-core`.
pub use fttr_core::zte_offline::{
    Frame, Info, RegIo, Stats, Zx279201, ADDR_MASK, DEVICE_PATH, FLAG_DATAPATH_READY,
    FLAG_TRANSPORT_READY, MAX_FRAME_LEN, TPID_2P5, TPID_ETH, TPID_LB, TPID_OMCI, UAPI_VERSION,
};

impl crate::platform::zte_zx279201::fpp::FppRegIo for Zx279201 {
    fn reg_read(&self, addr: u32) -> std::io::Result<u32> {
        Zx279201::reg_read(self, addr)
    }

    fn reg_write(&self, addr: u32, value: u32) -> std::io::Result<()> {
        Zx279201::reg_write(self, addr, value)
    }

    fn with_register_transaction<T>(
        &self,
        run: impl FnOnce() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        Zx279201::with_register_transaction(self, run)
    }
}
