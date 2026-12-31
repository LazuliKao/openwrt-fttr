pub mod adapters;
pub mod capabilities;
pub mod command;
pub mod config;
pub mod cwmp_ids;
pub mod diagnostics;
pub mod fec;
#[cfg(feature = "platform-fiberhome-an4475-g2")]
pub mod fiberhome;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod h3c_diagnostics;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod h3c_firmware;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod h3c_firmware_source;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod h3c_fmcs;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod h3c_offline;
#[cfg(feature = "platform-h3c-hm2004-du")]
pub mod h3c_resources;
pub mod hl202_identity;
pub mod hl202_ipc;
pub mod hl202_request;
pub mod hl202_script;
pub mod inventory;
pub mod legacy_ipc;
#[cfg(feature = "npu")]
pub mod npu_admission;
#[cfg(feature = "npu")]
pub mod npu_hooks;
#[cfg(feature = "npu")]
pub mod npu_ppe;
#[cfg(feature = "npu")]
pub mod npu_settings;
#[cfg(feature = "npu")]
pub mod npu_status;
pub mod omci_management;
pub mod onu_id;
pub mod optical_config;
pub mod optical_owner;
pub mod platform;
pub mod ploam;
pub mod ppe_config;
pub mod resources;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub mod tianyi_fpga;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub mod tianyi_offline;
#[cfg(feature = "platform-tianyi-tyfza1")]
pub mod tianyi_optical;
pub mod ux3326_temp_comp;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub mod zte_calibration;
#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub mod zte_offline;
#[cfg(feature = "platform-zte-zx279201-zwrt")]
pub mod zwrt;

/// Lowercase hex-encoded SHA-256 digest (64 chars).
///
/// Encodes each digest byte explicitly instead of using the `LowerHex` impl on
/// the digest type, which sha2 0.11 dropped in favour of `hybrid_array` and
/// which differs between the sha2 versions used across this workspace.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
