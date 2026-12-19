// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

use super::adapter::{PlatformAdapter, PlatformDescriptor, PlatformId};

#[derive(Debug)]
pub struct Hm2004Du;

#[cfg(feature = "platform-h3c-hm2004-du")]
mod backend;

#[cfg(all(feature = "platform-h3c-hm2004-du", feature = "device-hl202"))]
use crate::controller::hl202;
#[cfg(feature = "platform-h3c-hm2004-du")]
use crate::controller::{attribute_probe, fec, inventory, lifetime, pon_mac, service, telemetry};
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod activation;
#[cfg(feature = "platform-h3c-hm2004-du")]
mod dataplane;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub(crate) mod health;
#[cfg(feature = "platform-h3c-hm2004-du")]
mod mac;
#[cfg(all(feature = "npu", feature = "platform-h3c-hm2004-du"))]
pub mod offload;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub(crate) mod runtime;
#[cfg(feature = "platform-h3c-hm2004-du")]
mod status;

#[cfg(feature = "platform-h3c-hm2004-du")]
pub use fttr_core::h3c_resources::{ONU_COUNT, RESOURCES};

#[cfg(feature = "platform-h3c-hm2004-du")]
static ACTIVE_RESOURCES: std::sync::OnceLock<super::resources::Resources> =
    std::sync::OnceLock::new();

/// Limit active slots to the driver's configured downstream port count when
/// the installed kmod exposes it (QWRT kmod-h3c-fmcs uses downstream_ports=4).
/// Fall back to the full 16-slot table when the parameter is absent.
#[cfg(feature = "platform-h3c-hm2004-du")]
pub(crate) fn active_resources() -> &'static super::resources::Resources {
    ACTIVE_RESOURCES.get_or_init(|| {
        let count = std::fs::read_to_string("/sys/module/h3c_fmcs/parameters/downstream_ports")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|&n| (1..=ONU_COUNT).contains(&n))
            .unwrap_or(ONU_COUNT);
        super::resources::Resources {
            onu_ids: &RESOURCES.onu_ids[..count],
            downstream_interfaces: &RESOURCES.downstream_interfaces[..count],
            allocations: &RESOURCES.allocations[..count],
            ..RESOURCES
        }
    })
}

#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod calibration;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod diagnostics;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod firmware;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod fmcs;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub(crate) mod omci;

impl PlatformAdapter for Hm2004Du {
    const DESCRIPTOR: PlatformDescriptor = PlatformId::H3cHm2004Du.descriptor();
}
