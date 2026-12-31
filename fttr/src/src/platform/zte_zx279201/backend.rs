// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ZTE ZX279201 implementation of `PlatformBackend`.
//!
//! Both the own `/dev/zx279201` build and the ZWRT `/dev/peripheral` build use
//! the shared runtime/control plane through the `driver` boundary. Compiling
//! both drivers into one image remains an explicit fail-closed error.

use super::{driver, health, runtime, ZteZx279201};
use crate::{
    platform::{
        adapter::{PlatformAdapter, PlatformDescriptor},
        backend::PlatformBackend,
        business_tx::{BusinessTransaction, EpochOmccGuard, OmccSessionGuard},
        context::{ChannelGuard, PlatformContext},
        resources::Resources,
        runtime::SelectionError,
    },
    pon_engine::{omci::session::OmciTransport, ploam::PloamFrame},
};
use fttr_core::platform::zx279201::Board;
use std::io;

fn ensure_unique_driver() -> io::Result<()> {
    driver::selected().map(|_| ())
}

impl PlatformBackend for ZteZx279201 {
    fn descriptor(&self) -> PlatformDescriptor {
        Self::DESCRIPTOR
    }

    fn resources(&self) -> &'static Resources {
        driver::selected()
            .expect("platform must be resolved before accessing resources")
            .resources
    }

    fn operations(&self) -> fttr_api::PlatformOperations {
        fttr_core::platform::operations(Self::DESCRIPTOR.id, false)
    }

    fn hardware_identity(&self) -> crate::platform::backend::PlatformHardwareIdentity {
        let board = Board::detect().ok();
        crate::platform::backend::PlatformHardwareIdentity {
            board_name: board.map(|board| board.name().into()),
            olt_hardware_type: Some("zx279201".into()),
            olt_hardware_label: Some("ZTE ZX279201 GPON mini-OLT".into()),
            is_asic: Some(true),
        }
    }

    fn registration_epoch(&self, id: u8) -> io::Result<Option<u64>> {
        ensure_unique_driver()?;
        runtime::open_epoch(id, None).map(Some)
    }

    fn transport(&self, id: u8, epoch: Option<u64>) -> io::Result<Box<dyn OmciTransport>> {
        ensure_unique_driver()?;
        runtime::open_transport(id, epoch)
    }

    fn omcc_session(&self, id: u8, epoch: Option<u64>) -> io::Result<Box<dyn OmccSessionGuard>> {
        ensure_unique_driver()?;
        // ZX201 management grants are established during ranging/Configure_Port-ID.
        runtime::open_epoch(id, epoch)?;
        Ok(Box::new(EpochOmccGuard))
    }

    fn begin_business(
        &self,
        id: u8,
        epoch: Option<u64>,
    ) -> io::Result<Box<dyn BusinessTransaction>> {
        ensure_unique_driver()?;
        Ok(Box::new(runtime::Zx201BusinessTransaction::open(
            id, epoch,
        )?))
    }

    fn channel(&self, id: u8, _channel: u16) -> io::Result<Box<dyn ChannelGuard>> {
        ensure_unique_driver()?;
        let _ = runtime::open_epoch(id, None)?;
        Ok(Box::new(runtime::Zx201ChannelGuard))
    }

    fn exchange_channel(&self, id: u8, channel: u16) -> io::Result<u16> {
        ensure_unique_driver()?;
        let _ = runtime::open_epoch(id, None)?;
        Ok(channel)
    }

    fn send_ploam(&self, frame: &PloamFrame, epoch: Option<u64>) -> io::Result<()> {
        ensure_unique_driver()?;
        runtime::send_ploam(frame, epoch)
    }

    fn revoke_business(&self, id: u8, epoch: Option<u64>) -> io::Result<()> {
        ensure_unique_driver()?;
        runtime::revoke_business_for_epoch(id, epoch)
    }

    fn watch(
        &self,
        platform: PlatformContext,
        id: u8,
        cancellation: std::sync::Arc<std::sync::atomic::AtomicBool>,
        _vendor: [u8; 4],
        requests: &std::sync::mpsc::Receiver<crate::controller::inventory::WorkerRequest>,
        wake: std::sync::Arc<crate::platform::openwrt::wake::Wake>,
        evidence: &std::sync::Mutex<crate::controller::health::OmciEvidence>,
    ) -> io::Result<()> {
        ensure_unique_driver()?;
        health::watch(platform, id, cancellation, requests, wake, evidence)
    }

    fn run(&self, platform: PlatformContext) -> Result<(), SelectionError> {
        let driver = driver::selected()
            .map_err(|_| SelectionError::DriverSelectionAmbiguous(Self::DESCRIPTOR.id))?;
        if let Err(err) = runtime::run(platform, driver) {
            eprintln!("[-] zte-zx279201 runtime exited with error: {err}");
            std::process::exit(1);
        }
        Ok(())
    }

    fn diagnostics(&self) -> Option<&dyn crate::platform::backend::PlatformDiagnostics> {
        driver::selected().ok()?.diagnostics
    }
}

#[cfg(all(
    test,
    any(
        feature = "platform-zte-zx279201",
        feature = "platform-zte-zx279201-zwrt"
    )
))]
mod tests {
    use super::*;
    use crate::platform::{adapter::PlatformId, context::PlatformContext};

    #[test]
    fn zwrt_backend_advertises_runtime_and_dual_backend_refuses_ambiguity() {
        let backend = ZteZx279201;
        let exclusive =
            cfg!(feature = "platform-zte-zx279201") != cfg!(feature = "platform-zte-zx279201-zwrt");
        assert_eq!(backend.operations().optical_control, exclusive);
        assert_eq!(backend.operations().omci_mib, exclusive);
        assert_eq!(backend.operations().onu_reboot, exclusive);
        assert_eq!(
            backend.operations().calibration_profile.is_some(),
            exclusive
        );
        if !cfg!(feature = "platform-zte-zx279201") {
            assert!(backend.diagnostics().is_none());
            assert!(!backend.operations().bosa_diagnostics);
        }
        #[cfg(feature = "platform-zte-zx279201-zwrt")]
        {
            if cfg!(feature = "platform-zte-zx279201") {
                let error = match backend.transport(0, None) {
                    Err(error) => error,
                    Ok(_) => panic!("ambiguous backend must refuse OMCI transport"),
                };
                assert_eq!(error.kind(), io::ErrorKind::Unsupported);
                assert!(error.to_string().contains("multiple ZX279201"));
                assert!(matches!(
                    backend.run(PlatformContext::test_context()),
                    Err(SelectionError::DriverSelectionAmbiguous(id))
                        if id == PlatformId::ZteZx279201
                ));
            }
        }
    }
}
