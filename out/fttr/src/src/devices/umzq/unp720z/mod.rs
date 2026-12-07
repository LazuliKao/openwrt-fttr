//! UMZQ UNP720Z, observed with SpecVersion `iHGU_2.4.0`, CWMP model `UNP720Z`.
//!
//! OMCI reuses the generic G.988 bridge. The model only adds what differs from
//! that bridge: its CWMP identity rule, its parameter contract, and the state in
//! which it ships the TR-069 Management Server (ME 340).
pub mod cwmp;

/// Vendor code of the GPON serial number, as the ONU identity reports it.
const VENDOR: &str = "UMZQ";
/// Equipment ID (ME 257) and CWMP ProductClass are both the bare model name.
pub(super) const PRODUCT_CLASS: &str = "UNP720Z";

pub(super) fn matches(vendor: &str, equipment: &str) -> bool {
    vendor == VENDOR && equipment == PRODUCT_CLASS
}

pub(super) fn matches_product_class(product_class: &str) -> bool {
    product_class == PRODUCT_CLASS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_requires_the_observed_vendor_code_and_the_bare_model() {
        assert!(matches("UMZQ", "UNP720Z"));
        assert!(!matches("UMZQ", "UNP720Z-OTHER"));
        assert!(!matches("H3CT", "UNP720Z"));
    }

    #[test]
    fn identity_is_scoped_to_the_model_without_a_serial_rule() {
        assert!(matches_product_class("UNP720Z"));
        assert!(!matches_product_class("UNP720"));
        assert!(!matches_product_class("UNP720Z-OTHER"));
        assert!(!matches_product_class(""));
    }
}
