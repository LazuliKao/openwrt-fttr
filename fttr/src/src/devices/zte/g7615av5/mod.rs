//! ZTE ZXHN G7615AV5 (China Mobile FTTR main gateway) CWMP identity rules.
//!
//! Only the CWMP data model is model-specific here; ONU-side configuration is
//! driven by the OLT and stays with the shared bridge implementation.
pub mod cwmp;

/// The Inform reports `ProductClass=G7615AV5` and a `ZTEG...` serial that
/// embeds the optical SN.
pub fn matches_cwmp(optical_sn: &str, product_class: &str, serial: &str) -> bool {
    if !product_class.contains("G7615") {
        return false;
    }
    if optical_sn.len() < 8 {
        return false;
    }
    serial.contains(optical_sn)
}
