//! Tianyi TYFZA1 implementation of the shared `PlatformBackend` boundary.
use super::{diagnostics::Tyfza1Diagnostics, health, omci, runtime, Tyfza1};
use crate::{
    controller::inventory::WorkerRequest,
    platform::{
        adapter::{PlatformAdapter, PlatformDescriptor},
        backend::{PlatformBackend, PlatformDiagnostics},
        context::{ChannelGuard, ManagementLease, PlatformContext},
        openwrt::wake::Wake,
        resources::Resources,
        runtime::SelectionError,
    },
    pon_engine::{omci::session::OmciTransport, ploam::PloamFrame},
};
use std::{
    io,
    sync::{atomic::AtomicBool, mpsc::Receiver, Arc},
};

impl PlatformBackend for Tyfza1 {
    fn descriptor(&self) -> PlatformDescriptor {
        Self::DESCRIPTOR
    }

    fn resources(&self) -> &'static Resources {
        super::active_resources()
    }

    fn operations(&self) -> fttr_api::PlatformOperations {
        fttr_api::PlatformOperations {
            optical_control: true,
            transceiver_telemetry: true,
            fpga_diagnostics: true,
            bosa_diagnostics: true,
            calibration_profile: Some(fttr_api::PlatformCalibrationProfile::Ux3326sFactory),
            npu_offload: false,
            omci_mib: true,
            downstream_fec: false,
        }
    }

    fn registration_epoch(&self, id: u8) -> io::Result<Option<u64>> {
        runtime::open_epoch(id, None).map(Some)
    }

    fn transport(&self, id: u8, epoch: Option<u64>) -> io::Result<Box<dyn OmciTransport>> {
        Ok(Box::new(omci::CaneOmciTransport::new(id, epoch)?))
    }

    fn management_lease(&self, id: u8, epoch: Option<u64>) -> io::Result<Box<dyn ManagementLease>> {
        Ok(Box::new(runtime::CaneManagementLease::open(id, epoch)?))
    }

    fn channel(&self, _id: u8, _channel: u16) -> io::Result<Box<dyn ChannelGuard>> {
        Ok(Box::new(runtime::CaneChannelGuard))
    }

    fn exchange_channel(&self, _id: u8, channel: u16) -> io::Result<u16> {
        Ok(channel)
    }

    fn send_ploam(&self, frame: &PloamFrame, epoch: Option<u64>) -> io::Result<()> {
        runtime::send_ploam(frame, epoch)
    }

    fn revoke_business(&self, id: u8, epoch: Option<u64>) -> io::Result<()> {
        runtime::revoke_business_for_epoch(id, epoch)
    }

    fn watch(
        &self,
        platform: PlatformContext,
        id: u8,
        cancellation: Arc<AtomicBool>,
        _vendor: [u8; 4],
        requests: &Receiver<WorkerRequest>,
        wake: Arc<Wake>,
    ) -> io::Result<()> {
        health::watch(platform, id, cancellation, requests, wake)
    }

    fn run(&self, platform: PlatformContext) -> Result<(), SelectionError> {
        runtime::run(platform);
        Ok(())
    }

    fn diagnostics(&self) -> Option<&dyn PlatformDiagnostics> {
        Some(&Tyfza1Diagnostics)
    }
}
