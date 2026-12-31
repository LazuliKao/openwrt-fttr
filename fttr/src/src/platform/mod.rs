// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

pub mod adapter;
pub(crate) mod backend;
pub mod business_tx;
pub mod context;
pub mod diagnostics;
pub mod fiberhome_an4475_g2;
pub mod h3c_hm2004_du;
#[cfg(any(
    feature = "platform-fiberhome-an4475-g2",
    feature = "platform-tianyi-tyfza1",
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub(crate) mod health_common;
pub mod openwrt;
pub mod resources;
pub mod runtime;
pub(crate) mod slot_epoch;
pub(crate) mod status;
pub mod tianyi_tyfza1;
#[cfg(any(
    feature = "platform-h3c-hm2004-du",
    feature = "platform-fiberhome-an4475-g2",
    feature = "platform-tianyi-tyfza1",
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub(crate) mod ubus_common;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub mod zte_zx279201;
