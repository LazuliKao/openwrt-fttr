//! Transport-independent types used by platform hardware diagnostics.
use std::{io, path::Path};

/// The status CLI only special-cases H3C's two in-progress/failure states.
/// Use runtime selection (not diagnostic-only selection), and validate the
/// same static resources a fresh CLI process would resolve in the daemon API.
pub fn runtime_firmware_failure_status() -> Option<&'static str> {
    #[cfg(feature = "platform-h3c-hm2004-du")]
    if crate::platform::detect().ok()? == crate::platform::adapter::PlatformId::H3cHm2004Du {
        crate::h3c_resources::RESOURCES.validate().ok()?;
        return match crate::h3c_firmware::get_fpga_status_with(crate::h3c_fmcs::read_fpga_reg) {
            crate::h3c_firmware::FpgaStatus::Programming => Some("programming"),
            crate::h3c_firmware::FpgaStatus::Failed => Some("failed"),
            _ => None,
        };
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegisterSpace {
    Register,
    Memory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BosaCalibrationEvidence {
    pub chip_id: u8,
    pub page: u8,
    pub table_bytes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OltInitEvidence {
    pub onu_id_offset: u8,
    pub serdes_status: u32,
    pub ram_init_status: u32,
    pub nni_eth_tpid: u32,
    pub nni_gem_port_offset: u32,
    pub vlan_type_cfg: u32,
}

/// Semantic MAC readback; raw registers are optional platform evidence.
#[derive(Clone, Copy, Debug)]
pub struct PonMacReadback {
    pub raw: Option<u32>,
    pub tx_enabled: Option<bool>,
    pub fec_enabled: Option<bool>,
}

fn unsupported(operation: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("platform {operation} is unavailable"),
    )
}

/// One platform-owned session, including multiword and memory-row operations.
/// Addresses belong to the selected platform's protocol, never CPU MMIO.
pub trait RegisterSession {
    fn read(
        &mut self,
        space: RegisterSpace,
        address: u32,
        row: u32,
        words: usize,
    ) -> io::Result<Vec<u32>>;
    fn write(
        &mut self,
        space: RegisterSpace,
        address: u32,
        row: u32,
        words: &[u32],
    ) -> io::Result<()>;
    fn pon_mac_readback(&mut self) -> io::Result<PonMacReadback> {
        Err(unsupported("MAC readback"))
    }
    fn set_optical_tx_enable(&mut self, _enabled: bool) -> io::Result<()> {
        Err(unsupported("optical TX control"))
    }
    fn set_downstream_fec_enable(&mut self, _enabled: bool) -> io::Result<()> {
        Err(unsupported("downstream FEC encoder control"))
    }
    fn initialize_olt(&mut self) -> io::Result<OltInitEvidence> {
        Err(unsupported("OLT initialization"))
    }
}

/// Optional hardware diagnostics. A platform need not have an FPGA or UX3326.
pub trait PlatformDiagnostics: Sync {
    /// Validate platform-specific limits before opening the endpoint.
    fn validate_register_access(
        &self,
        _space: RegisterSpace,
        _address: u32,
        _row: u32,
        _words: usize,
    ) -> io::Result<()> {
        Err(unsupported("register access"))
    }
    /// Keep one exclusive session alive across read-modify-write and readback.
    fn open_registers(&self, _endpoint: &Path) -> io::Result<Box<dyn RegisterSession>> {
        Err(unsupported("register session"))
    }
    fn read_fpga_reg(&self, _address: u32) -> io::Result<u32> {
        Err(unsupported("FPGA read"))
    }
    fn write_fpga_reg(&self, _address: u32, _value: u32) -> io::Result<()> {
        Err(unsupported("FPGA write"))
    }
    fn read_bosa_reg(&self, _address: u32) -> io::Result<u32> {
        Err(unsupported("BOSA read"))
    }
    fn write_bosa_reg(&self, _address: u32, _value: u32) -> io::Result<()> {
        Err(unsupported("BOSA write"))
    }
    fn load_bitstream(&self, _path: &Path) -> io::Result<()> {
        Err(unsupported("FPGA loading"))
    }
    fn firmware_status(&self) -> String {
        "unsupported".into()
    }
    fn set_optical_tx_enable(&self, _enabled: bool) -> io::Result<()> {
        Err(unsupported("optical TX control"))
    }
    fn calibrate_bosa(&self, _source: &Path, _offset: u64) -> io::Result<BosaCalibrationEvidence> {
        Err(unsupported("BOSA calibration"))
    }
    fn get_optical_tx_enable(&self) -> io::Result<bool> {
        Err(unsupported("optical TX readback"))
    }
}

/// Resolve the endpoint-oriented `hardware` command. Only FiberHome exposes
/// register sessions; the other platforms retain the trait's unsupported
/// session/validation errors, as in their runtime diagnostics implementations.
pub fn detect_register_diagnostics(
) -> Result<&'static dyn PlatformDiagnostics, crate::platform::SelectionError> {
    #[cfg(any(
        feature = "platform-fiberhome-an4475-g2",
        feature = "platform-h3c-hm2004-du",
        feature = "platform-tianyi-tyfza1",
        feature = "platform-zte-zx279201",
        feature = "platform-zte-zx279201-zwrt"
    ))]
    use crate::platform::adapter::PlatformId;
    let id = crate::platform::detect_diagnostics()?;
    match id {
        #[cfg(feature = "platform-fiberhome-an4475-g2")]
        PlatformId::FiberhomeAn4475G2 => Ok(&crate::fiberhome::diagnostics::FslDiagnostics),
        #[cfg(feature = "platform-h3c-hm2004-du")]
        PlatformId::H3cHm2004Du => Ok(&UnsupportedRegisterDiagnostics),
        #[cfg(feature = "platform-tianyi-tyfza1")]
        PlatformId::TianyiTyfza1 => Ok(&UnsupportedRegisterDiagnostics),
        #[cfg(any(
            feature = "platform-zte-zx279201",
            feature = "platform-zte-zx279201-zwrt"
        ))]
        PlatformId::ZteZx279201 => {
            #[cfg(all(
                feature = "platform-zte-zx279201",
                not(feature = "platform-zte-zx279201-zwrt")
            ))]
            {
                return Ok(&crate::zte_offline::ZteOffline);
            }
            #[cfg(not(all(
                feature = "platform-zte-zx279201",
                not(feature = "platform-zte-zx279201-zwrt")
            )))]
            {
                return Ok(&UnsupportedRegisterDiagnostics);
            }
        }
        #[allow(unreachable_patterns)]
        _ => Err(crate::platform::SelectionError::BackendNotImplemented(id)),
    }
}

#[cfg(any(
    feature = "platform-h3c-hm2004-du",
    feature = "platform-tianyi-tyfza1",
    feature = "platform-zte-zx279201-zwrt"
))]
struct UnsupportedRegisterDiagnostics;
#[cfg(any(
    feature = "platform-h3c-hm2004-du",
    feature = "platform-tianyi-tyfza1",
    feature = "platform-zte-zx279201-zwrt"
))]
impl PlatformDiagnostics for UnsupportedRegisterDiagnostics {}
