// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

pub(crate) mod bearers;
pub(crate) mod command;
pub mod netifd;
pub mod network;
#[cfg(all(
    feature = "npu",
    any(
        feature = "platform-h3c-hm2004-du",
        feature = "platform-fiberhome-an4475-g2"
    )
))]
pub mod npu;
pub mod onu_lock;
pub mod packet;
#[cfg(any(
    feature = "platform-fiberhome-an4475-g2",
    feature = "platform-tianyi-tyfza1",
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub(crate) mod port_gate;
pub(crate) mod ppe_config;
pub mod service;
#[cfg(any(
    feature = "platform-h3c-hm2004-du",
    feature = "platform-fiberhome-an4475-g2",
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub(crate) mod vport;
pub(crate) mod wake;

pub use netifd::NetifdClient;
pub use service::ServiceClient;
