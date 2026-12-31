// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Own `/dev/zx279201` + UX3326 + VLAN VPORT backend.

pub mod abi;
pub(crate) mod hardware;
pub mod omci;
pub mod resources;
pub mod rx;
pub(crate) mod vport;

use super::{Downstream, OpenedDriver, RetireCompletion};
use std::{io, sync::atomic::AtomicBool};

pub(super) fn open() -> io::Result<OpenedDriver> {
    hardware::open()
}

struct UapiDownstream;

static UAPI_DOWNSTREAM: UapiDownstream = UapiDownstream;

impl Downstream for UapiDownstream {
    fn nni_present(&self) -> bool {
        vport::nni_present()
    }

    fn nni_name(&self) -> &'static str {
        vport::NNI_IFACE
    }

    fn bring_nni_up(&self, stopping: &AtomicBool) -> io::Result<()> {
        vport::bring_nni_up(stopping)
    }

    fn is_owned_port(&self, iface: &str, onu_id: u8) -> bool {
        vport::is_owned_port(iface, onu_id)
    }

    fn set_port_up(&self, onu_id: u8, up: bool) -> io::Result<()> {
        vport::set_port_up(onu_id, up)
    }

    fn bring_all_ports_down(&self) -> io::Result<()> {
        vport::bring_all_ports_down()
    }

    fn remove_ports(&self) -> io::Result<()> {
        vport::remove_ports()
    }

    fn gem_vid(&self, onu_id: u8) -> u16 {
        vport::gem_vid(onu_id)
    }

    fn retire_port(&self, onu_id: u8) -> io::Result<RetireCompletion> {
        vport::set_port_up(onu_id, false)?;
        Ok(RetireCompletion::Confirmed)
    }
}

pub(super) fn downstream() -> &'static dyn Downstream {
    &UAPI_DOWNSTREAM
}
