// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Serialized OMCI liveness, diagnostic requests, and per-ONU VPORT carrier
//! gating on ZTE ZX279201 mini-OLT boards.
//!
//! Delegates to the shared multi-platform monitor in [`crate::platform::health_common`].

use super::runtime;
use crate::{
    controller::{health::OmciEvidence, inventory},
    platform::{
        context::PlatformContext,
        health_common::{watch_omci_liveness, WatchConfig},
        openwrt::wake::Wake,
    },
};
use std::{
    io,
    sync::{atomic::AtomicBool, mpsc::Receiver, Arc},
};

pub(super) fn watch(
    platform: PlatformContext,
    id: u8,
    cancellation: Arc<AtomicBool>,
    requests: &Receiver<inventory::WorkerRequest>,
    wake: Arc<Wake>,
    evidence: &std::sync::Mutex<OmciEvidence>,
) -> io::Result<()> {
    let epoch = runtime::open_epoch(id, platform.epoch_for(id)?)?;
    watch_omci_liveness(
        platform,
        id,
        cancellation,
        requests,
        wake,
        evidence,
        WatchConfig {
            thread_name: "zte-port-watch",
            label: "ZTE-ZX279201",
            supports_omci_mailbox: false,
            set_port_up: move |up| runtime::set_health_gate(id, epoch, up),
        },
    )
}
