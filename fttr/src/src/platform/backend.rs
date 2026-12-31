//! Platform operation contract and the single implementation registration point.
use super::{
    adapter::{PlatformDescriptor, PlatformId},
    business_tx::{BusinessTransaction, OmccSessionGuard},
    context::{ChannelGuard, PlatformContext},
    openwrt::wake::Wake,
    resources::Resources,
    runtime::SelectionError,
};
use crate::{
    controller::inventory::WorkerRequest,
    pon_engine::{omci::session::OmciTransport, ploam::PloamFrame},
};
pub(crate) use fttr_core::diagnostics::PlatformDiagnostics;
use std::{
    fmt::Debug,
    io,
    sync::{atomic::AtomicBool, mpsc::Receiver, Arc},
};

/// Runtime OLT hardware identity reported by backends with multiple hardware
/// variants (e.g. Tianyi TYFZA1 FPGA vs UMM1001M ASIC revisions).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PlatformHardwareIdentity {
    pub board_name: Option<String>,
    pub olt_hardware_type: Option<String>,
    pub olt_hardware_label: Option<String>,
    pub is_asic: Option<bool>,
}

/// Shared workers hold this interface, never a concrete platform implementation.
pub(crate) trait PlatformBackend: Debug + Sync {
    fn descriptor(&self) -> PlatformDescriptor;
    fn resources(&self) -> &'static Resources;
    fn all_allocations(&self) -> &'static [super::resources::OnuResources] {
        self.resources().allocations
    }
    fn operations(&self) -> fttr_api::PlatformOperations {
        fttr_api::PlatformOperations::default()
    }
    fn hardware_identity(&self) -> PlatformHardwareIdentity {
        PlatformHardwareIdentity::default()
    }
    fn registration_epoch(&self, _id: u8) -> io::Result<Option<u64>> {
        Ok(None)
    }
    fn transport(&self, id: u8, epoch: Option<u64>) -> io::Result<Box<dyn OmciTransport>>;
    /// Opens management access for `epoch`, ensuring any platform-specific OMCC
    /// grants are ready even before the ONU model is known.
    /// Must NEVER send business `0x0A` PLOAM, write business DBA grant floors,
    /// or revoke persistent business forwarding on open or drop.
    fn omcc_session(&self, id: u8, epoch: Option<u64>) -> io::Result<Box<dyn OmccSessionGuard>>;
    /// Opens a business provisioning transaction bound to `epoch`.
    fn begin_business(
        &self,
        id: u8,
        epoch: Option<u64>,
    ) -> io::Result<Box<dyn BusinessTransaction>>;
    fn channel(&self, id: u8, channel: u16) -> io::Result<Box<dyn ChannelGuard>>;
    fn exchange_channel(&self, id: u8, channel: u16) -> io::Result<u16>;
    fn send_ploam(&self, frame: &PloamFrame, epoch: Option<u64>) -> io::Result<()>;
    fn revoke_business(&self, _id: u8, _epoch: Option<u64>) -> io::Result<()> {
        Err(unsupported("business forwarding revocation"))
    }
    fn run(&self, platform: PlatformContext) -> Result<(), SelectionError>;

    fn diagnostics(&self) -> Option<&dyn PlatformDiagnostics> {
        None
    }
    fn health_diagnostic(&self, _platform: PlatformContext) -> io::Result<()> {
        Err(unsupported("evidence diagnostic"))
    }
    fn watch(
        &self,
        _platform: PlatformContext,
        _id: u8,
        _cancellation: Arc<AtomicBool>,
        _vendor: [u8; 4],
        _requests: &Receiver<WorkerRequest>,
        _wake: Arc<Wake>,
        _evidence: &std::sync::Mutex<crate::controller::health::OmciEvidence>,
    ) -> io::Result<()> {
        Err(unsupported("evidence monitor"))
    }
}

pub(crate) fn resolve(id: PlatformId) -> Result<&'static dyn PlatformBackend, SelectionError> {
    if !super::runtime::is_compiled(id) {
        return Err(SelectionError::PlatformNotCompiled(id));
    }
    #[allow(unreachable_patterns)]
    match id {
        #[cfg(feature = "platform-h3c-hm2004-du")]
        PlatformId::H3cHm2004Du => Ok(&super::h3c_hm2004_du::Hm2004Du),
        #[cfg(feature = "platform-fiberhome-an4475-g2")]
        PlatformId::FiberhomeAn4475G2 => Ok(&super::fiberhome_an4475_g2::An4475G2),
        #[cfg(feature = "platform-tianyi-tyfza1")]
        PlatformId::TianyiTyfza1 => Ok(&super::tianyi_tyfza1::Tyfza1),
        #[cfg(any(
            feature = "platform-zte-zx279201",
            feature = "platform-zte-zx279201-zwrt"
        ))]
        PlatformId::ZteZx279201 => Ok(super::zte_zx279201::resolve()?),
        _ => Err(SelectionError::BackendNotImplemented(id)),
    }
}

pub(crate) fn unsupported(operation: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("platform {operation} is unavailable"),
    )
}

pub(crate) fn resolve_diagnostics(
    id: PlatformId,
) -> Result<&'static dyn PlatformDiagnostics, SelectionError> {
    if !super::runtime::is_compiled(id) {
        return Err(SelectionError::PlatformNotCompiled(id));
    }
    #[cfg(feature = "platform-fiberhome-an4475-g2")]
    if id == PlatformId::FiberhomeAn4475G2 {
        return Ok(&super::fiberhome_an4475_g2::diagnostics::FslDiagnostics);
    }
    resolve(id)?
        .diagnostics()
        .ok_or(SelectionError::BackendNotImplemented(id))
}

/// Compile-time runtime operations; never opens a device or treats a diagnostic
/// implementation as a fully initialized runtime.
pub(crate) fn compiled_operations() -> impl Iterator<Item = fttr_api::PlatformOperations> {
    [
        PlatformId::H3cHm2004Du,
        PlatformId::FiberhomeAn4475G2,
        PlatformId::TianyiTyfza1,
        PlatformId::ZteZx279201,
    ]
    .into_iter()
    .filter_map(|id| resolve(id).ok())
    .map(|backend| backend.operations())
}
